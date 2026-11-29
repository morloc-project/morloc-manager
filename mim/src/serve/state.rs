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

/// The one environment with a server, running or exited, for a command
/// given no environment. Servers this run cannot see are named only when
/// there is no other.
pub(crate) fn sole_recorded_serve() -> Result<(Scope, String)> {
    let mut seen = Vec::new();
    let mut unknown = Vec::new();
    for scope in [Scope::Local, Scope::System] {
        for env in cfg::list_env_names(scope) {
            let state = match cfg::read_serve_runtime(scope, &env) {
                Ok(None) => continue,
                Err(_) => container::Probe::Unknown(String::new()),
                Ok(Some(rt)) => match &rt.handle {
                    ServeHandle::Container { name, launch, store } => match served(store, name, launch) {
                        Served::Running { .. } | Served::Exited { .. } => container::Probe::Present,
                        Served::Gone => container::Probe::Absent,
                        Served::Unknown(why) => container::Probe::Unknown(why),
                    },
                    handle => serve_handle_probe(handle),
                },
            };
            match state {
                container::Probe::Present => seen.push((scope, env)),
                container::Probe::Unknown(_) => unknown.push((scope, env)),
                container::Probe::Absent => {}
            }
        }
    }
    let several = |found: &[(Scope, String)], what: &str| {
        let names: Vec<&str> = found.iter().map(|(_, n)| n.as_str()).collect();
        ManagerError::EnvError(format!("{what}. Name one with --env:\n  {}", names.join("\n  ")))
    };
    match (seen.len(), unknown.len()) {
        (1, _) => Ok(seen.remove(0)),
        (0, 0) => Err(ManagerError::EnvError(format!("No server running{}", sudo_hint()))),
        (0, _) => Err(several(&unknown, "mim cannot tell whether these environments are serving")),
        _ => Err(several(&seen, "Several environments have a server")),
    }
}

/// SERVE-7: every server mim knows of: each environment's recorded one,
/// running, exited or unknown, then each container an engine holds with a
/// serve label that no record claims. Nothing is read from a container's
/// name.
pub(crate) fn running_servers() -> Vec<serve::ServeContainerInfo> {
    let mut out = Vec::new();
    let mut claimed = Vec::new();
    // An unreadable record is listed once, unknown, and its labelled
    // container is taken for it.
    let mut unreadable = Vec::new();
    for scope in [Scope::Local, Scope::System] {
        for env in cfg::list_env_names(scope) {
            let rt = match cfg::read_serve_runtime(scope, &env) {
                Ok(Some(rt)) => rt,
                Ok(None) => continue,
                Err(_) => {
                    unreadable.push((scope_label(scope), env.clone()));
                    out.push(serve::ServeContainerInfo {
                        name: "-".to_string(),
                        env: env.clone(),
                        ports: "-".to_string(),
                        status: "unknown (unreadable serve record)".to_string(),
                        mode: "-".to_string(),
                        modules: "-".to_string(),
                        url: "-".to_string(),
                    });
                    continue;
                }
            };
            let (name, status) = match &rt.handle {
                ServeHandle::Native { pid, .. } => {
                    let state = match serve_handle_probe(&rt.handle) {
                        container::Probe::Present => "running",
                        container::Probe::Unknown(_) => "unknown",
                        container::Probe::Absent => continue,
                    };
                    (format!("native:{env}"), format!("{state} (native, pid {pid})"))
                }
                ServeHandle::Container { name, launch, store } => {
                    claimed.push(launch.clone());
                    let state = match served(store, name, launch) {
                        Served::Running { .. } => "running",
                        Served::Exited { .. } => "exited",
                        Served::Unknown(_) => "unknown",
                        Served::Gone => continue,
                    };
                    (name.clone(), format!("{state} ({})", store.engine.name()))
                }
            };
            out.push(serve::ServeContainerInfo {
                name,
                env: env.clone(),
                ports: rt.port.to_string(),
                status,
                mode: rt.mode(),
                modules: rt.modules_summary(),
                url: if rt.token_required { format!("{} (token)", rt.url()) } else { rt.url() },
            });
        }
    }
    for engine in [ContainerEngine::Podman, ContainerEngine::Docker] {
        if !container::engine_installed(engine) {
            continue;
        }
        let Ok(found) = container::labelled_serve_containers(engine) else { continue };
        for c in found {
            if claimed.contains(&c.launch) || unreadable.contains(&(c.scope.as_str(), c.env.clone())) {
                continue;
            }
            let state = if c.running { "running" } else { "exited" };
            out.push(serve::ServeContainerInfo {
                status: format!("{state} ({}, no record: {})", engine.name(), c.name),
                name: c.name,
                env: if c.env.is_empty() { "-".to_string() } else { c.env },
                ports: "-".to_string(),
                mode: "-".to_string(),
                modules: "-".to_string(),
                url: "-".to_string(),
            });
        }
    }
    out
}

/// A scope as its serve label spells it.
pub(crate) fn scope_label(scope: Scope) -> &'static str {
    match scope {
        Scope::Local => "local",
        Scope::System => "system",
    }
}

/// Is the serve behind this handle still live? (dispatches on the stored handle,
/// not the env's current backend).
pub(crate) fn serve_handle_probe(handle: &ServeHandle) -> container::Probe {
    match handle {
        ServeHandle::Native { pid, pgid, start, boot } => {
            native_serve_probe(*pid, *pgid, *start, boot.as_deref())
        }
        ServeHandle::Container { name, launch, store } => container_serve_probe(store, name, launch),
    }
}

/// What has become of a container serve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Served {
    /// Running; `id` names the container (none for an apptainer instance).
    Running { id: Option<String> },
    /// Its container is there but exited.
    Exited { id: String },
    /// No container of this launch is there.
    Gone,
    Unknown(String),
}

/// SERVE-3: what has become of the serve launched as `launch` under `name`,
/// asked only of the store it was started in. Another store, or an engine
/// that cannot answer, is unknown; a container of that name that another
/// launch made is not this serve.
pub(crate) fn served(store: &ContainerStore, name: &str, launch: &str) -> Served {
    match container::current_store(store.engine) {
        Err(why) => {
            return Served::Unknown(format!(
                "it was started in {store}, and this run cannot tell which {} store it reaches ({why})",
                store.engine.name()
            ))
        }
        Ok(current) if current != *store => {
            return Served::Unknown(format!(
                "it was started in {store}, and this run reaches {current}. Run mim as the user, and \
                 with the engine settings, that started it"
            ))
        }
        Ok(_) => {}
    }
    let unanswered = |why: String| {
        Served::Unknown(format!("the container engine did not answer ({why}). Retry where the engine is reachable"))
    };
    if store.engine == ContainerEngine::Apptainer {
        return match serve::apptainer_instance_running(name) {
            Ok(true) => Served::Running { id: None },
            Ok(false) => Served::Gone,
            Err(why) => unanswered(why),
        };
    }
    match container::inspect_container(store.engine, name) {
        Err(why) => unanswered(why),
        Ok(Some(c)) if c.launch == launch => {
            if c.running { Served::Running { id: Some(c.id) } } else { Served::Exited { id: c.id } }
        }
        Ok(_) => Served::Gone,
    }
}

/// Whether a container serve is running, as a probe.
pub(crate) fn container_serve_probe(store: &ContainerStore, name: &str, launch: &str) -> container::Probe {
    match served(store, name, launch) {
        Served::Running { .. } => container::Probe::Present,
        Served::Exited { .. } | Served::Gone => container::Probe::Absent,
        Served::Unknown(why) => container::Probe::Unknown(why),
    }
}

/// Whether environment `name` has a live server, by its serve record. A
/// record that cannot be read is unknown.
pub(crate) fn env_serve_probe(scope: Scope, name: &str) -> container::Probe {
    match cfg::read_serve_runtime(scope, name) {
        Ok(None) => container::Probe::Absent,
        Ok(Some(rt)) => serve_handle_probe(&rt.handle),
        Err(e) => container::Probe::Unknown(e.to_string()),
    }
}

/// SERVE-3: make way for a new server of environment `name`. A server that is
/// running is replaced with `force` and refused without it; one that may be
/// running, because its engine does not answer, is refused either way.
pub(crate) fn clear_for_start(scope: Scope, name: &str, force: bool, verbose: bool) -> Result<()> {
    let Some(rt) = cfg::read_serve_runtime(scope, name)? else { return Ok(()) };
    let probe = match &rt.handle {
        ServeHandle::Container { name: cname, launch, store } => match served(store, cname, launch) {
            // An exited container of this serve is its own leftover.
            Served::Exited { .. } => return serve::stop_serve_container(store, cname, launch, verbose),
            Served::Running { .. } => container::Probe::Present,
            Served::Gone => container::Probe::Absent,
            Served::Unknown(why) => container::Probe::Unknown(why),
        },
        handle => serve_handle_probe(handle),
    };
    match probe {
        container::Probe::Absent => Ok(()),
        container::Probe::Unknown(why) => {
            Err(ManagerError::EnvError(format!("cannot tell whether '{name}' is already serving: {why}.")))
        }
        container::Probe::Present if !force => Err(ManagerError::EnvError(format!(
            "'{name}' is already serving on {}:{}. Use --force to replace.",
            rt.host, rt.port
        ))),
        container::Probe::Present => stop_by_handle(&rt.handle, verbose),
    }
}

/// Fail with `serving` when the env has a live server, and also when the
/// engine cannot say: the callers are about to move or delete what a server
/// would be running from.
pub(crate) fn require_not_serving(scope: Scope, name: &str, serving: String) -> Result<()> {
    refuse_unless_absent(env_serve_probe(scope, name), serving)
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
/// group or a container in its store) regardless of the env's current
/// backend, so migration or a dual-backend serve never strands a server.
/// `forget` drops the record, readable or not, and signals nothing.
pub(crate) fn stop_serve(scope: Scope, env_name: &str, forget: bool, verbose: bool) -> Result<()> {
    if forget {
        if !cfg::serve_record_exists(scope, env_name) {
            return Err(ManagerError::EnvError(format!("'{env_name}' has no serve record")));
        }
        cfg::remove_serve_runtime(scope, env_name);
        eprintln!("Removed the serve record of '{env_name}'; nothing was signalled.");
        return Ok(());
    }
    let Some(rt) = cfg::read_serve_runtime(scope, env_name)? else {
        return Err(ManagerError::EnvError(format!(
            "No serve running for environment '{env_name}'{}",
            sudo_hint()
        )));
    };
    // SERVE-3: a stale record is dropped; an unknown one is kept and refused.
    let stale = match &rt.handle {
        ServeHandle::Native { pid, pgid, start, boot } => {
            match stop_native_serve(*pid, *pgid, *start, boot.as_deref())? {
                NativeStop::Stopped => None,
                NativeStop::Stale(why) => Some(why),
            }
        }
        ServeHandle::Container { name, launch, store } => match served(store, name, launch) {
            Served::Unknown(why) => {
                return Err(ManagerError::EnvError(format!(
                    "cannot tell whether '{env_name}' is serving: {why}. `mim stop --forget` drops its record."
                )))
            }
            Served::Gone => Some("its container is gone".to_string()),
            Served::Exited { .. } => {
                serve::stop_serve_container(store, name, launch, verbose)?;
                Some("its container had exited, and is removed".to_string())
            }
            Served::Running { .. } => {
                serve::stop_serve_container(store, name, launch, verbose)?;
                None
            }
        },
    };
    cfg::remove_serve_runtime(scope, env_name);
    match stale {
        Some(why) => eprintln!("'{env_name}' was not serving: {why}. Removed its stale serve record."),
        None => eprintln!("Stopped serving environment: {env_name}"),
    }
    Ok(())
}

/// Tear down a running serve by its stored launch handle (backend-independent).
pub(crate) fn stop_by_handle(handle: &ServeHandle, verbose: bool) -> Result<()> {
    match handle {
        ServeHandle::Native { pid, pgid, start, boot } => {
            stop_native_serve(*pid, *pgid, *start, boot.as_deref()).map(|_| ())
        }
        ServeHandle::Container { name, launch, store } => serve::stop_serve_container(store, name, launch, verbose),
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

    fn record(scope: Scope, name: &str, handle: ServeHandle) {
        let ec = EnvironmentConfig::new_backend(
            name.to_string(), Backend::Container(ContainerEngine::Docker), "base:1".to_string(), None, None,
            Vec::new(), Vec::new(),
        );
        crate::test_fixtures::write_env(scope, name, &ec).unwrap();
        let rt = ServeRuntime {
            mcp: Vec::new(),
            api: Vec::new(),
            eval: false,
            host: "127.0.0.1".to_string(),
            port: 8080,
            token_required: false,
            handle,
        };
        cfg::write_serve_runtime(scope, name, &rt).unwrap();
    }

    /// A docker serve recorded in the store this run reaches, or, with
    /// `other`, in another uid's.
    fn docker_serve(other: bool) -> ServeHandle {
        let mut store = container::current_store(ContainerEngine::Docker).unwrap();
        if other {
            store.uid += 1;
        }
        ServeHandle::Container { name: "morloc-serve-u-e".to_string(), launch: "L".to_string(), store }
    }

    /// SERVE-7: a container server the engine cannot vouch for is listed as
    /// unknown, as a native one is, not left out.
    #[test]
    fn status_lists_a_server_its_engine_cannot_vouch_for() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        record(Scope::Local, "e", docker_serve(false));
        let _engine = container::test_engine::use_program(container::test_engine::UNANSWERING);
        let listed = running_servers();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].status, "unknown (docker)");
    }

    /// SERVE-3: a server started in another store is unknown to this run,
    /// whatever this run's engine says: nothing is stopped, started over it
    /// or forgotten, and the refusal names both stores.
    #[test]
    fn a_server_in_another_store_is_unknown_and_its_record_kept() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        record(Scope::Local, "e", docker_serve(true));
        for engine in ["/usr/bin/true", container::test_engine::UNANSWERING] {
            let _engine = container::test_engine::use_program(engine);
            let err = stop_serve(Scope::Local, "e", false, false).unwrap_err();
            assert!(err.to_string().contains("this run reaches docker as uid"), "{err}");
            for force in [false, true] {
                let err = clear_for_start(Scope::Local, "e", force, false).unwrap_err();
                assert!(err.to_string().contains("cannot tell whether 'e' is already serving"), "{err}");
            }
            assert!(matches!(env_serve_probe(Scope::Local, "e"), container::Probe::Unknown(_)));
            assert_eq!(running_servers()[0].status, "unknown (docker)");
            let err = crate::environment::remove_environment(Some(ContainerEngine::Docker), Scope::Local, "e")
                .unwrap_err();
            assert!(err.to_string().contains("this run reaches docker as uid"), "{err}");
            assert!(cfg::read_serve_runtime(Scope::Local, "e").unwrap().is_some(), "the record is kept");
        }
    }

    /// SERVE-3: a container under the serve's name that another launch made
    /// is not the serve: the serve is gone, and the container is left alone.
    #[test]
    fn a_container_another_launch_made_is_not_the_serve() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        record(Scope::Local, "e", docker_serve(false));
        let _engine = container::test_engine::use_program(container::test_engine::UNANSWERING);
        let _answer = container::test_engine::answer_inspect(Ok("other-id\tmorloc-serve-u-e\ttrue\tM\te\tlocal"));
        assert_eq!(env_serve_probe(Scope::Local, "e"), container::Probe::Absent);
        assert!(clear_for_start(Scope::Local, "e", false, false).is_ok());
        stop_serve(Scope::Local, "e", false, false).unwrap();
        assert!(cfg::read_serve_runtime(Scope::Local, "e").unwrap().is_none());
    }

    /// SERVE-3: a serve whose container exited is not running; its own
    /// container is removed, by id, before the next start.
    #[test]
    fn a_serve_whose_container_exited_is_not_running() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        record(Scope::Local, "e", docker_serve(false));
        let _answer = container::test_engine::answer_inspect(Ok("id\tmorloc-serve-u-e\tfalse\tL\te\tlocal"));
        assert_eq!(env_serve_probe(Scope::Local, "e"), container::Probe::Absent);
        assert_eq!(running_servers()[0].status, "exited (docker)");
        {
            let _engine = container::test_engine::use_program(container::test_engine::UNANSWERING);
            let err = clear_for_start(Scope::Local, "e", false, false).unwrap_err();
            assert!(err.to_string().contains("could not remove container morloc-serve-u-e (id)"), "{err}");
        }
        let _engine = container::test_engine::use_program("/usr/bin/true");
        assert!(clear_for_start(Scope::Local, "e", false, false).is_ok());
    }

    /// SERVE-3: a record that names no store is refused by start and stop,
    /// which name its container, listed unknown, and dropped by --forget.
    #[test]
    fn a_record_without_a_store_is_refused_until_forgotten() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        record(Scope::Local, "e", docker_serve(false));
        let path = cfg::env_serve_runtime_path(Scope::Local, "e");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"host":"127.0.0.1","port":8080,"handle":{"backend":"container","engine":"podman","name":"morloc-serve-u-e"}}"#,
        )
        .unwrap();
        let _engine = container::test_engine::use_program("/usr/bin/true");
        let err = stop_serve(Scope::Local, "e", false, false).unwrap_err().to_string();
        assert!(err.contains("is not one this mim can read"), "{err}");
        assert!(err.contains("`podman stop morloc-serve-u-e`"), "{err}");
        assert!(err.contains("`mim stop --forget --env e`"), "{err}");
        for force in [false, true] {
            let err = clear_for_start(Scope::Local, "e", force, false).unwrap_err();
            assert!(err.to_string().contains("is not one this mim can read"), "{err}");
        }
        assert!(matches!(env_serve_probe(Scope::Local, "e"), container::Probe::Unknown(_)));
        assert_eq!(running_servers()[0].status, "unknown (unreadable serve record)");
        let err = crate::environment::remove_environment(Some(ContainerEngine::Docker), Scope::Local, "e").unwrap_err();
        assert!(err.to_string().contains("is not one this mim can read"), "{err}");
        assert!(path.is_file(), "the record is kept");
        stop_serve(Scope::Local, "e", true, false).unwrap();
        assert!(!path.is_file());
    }


    /// A command given no environment takes the one server this run sees,
    /// running or exited, over servers it cannot see.
    #[test]
    fn the_sole_server_is_the_one_this_run_can_see() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        record(Scope::Local, "mine", docker_serve(false));
        record(Scope::Local, "theirs", docker_serve(true));
        let _answer = container::test_engine::answer_inspect(Ok("id\tmorloc-serve-u-e\tfalse\tL\te\tlocal"));
        assert_eq!(sole_recorded_serve().unwrap(), (Scope::Local, "mine".to_string()));
        let _gone = container::test_engine::answer_inspect(Err("Error: No such container: x"));
        let err = sole_recorded_serve().unwrap_err().to_string();
        assert!(err.contains("cannot tell whether these environments are serving. Name one with --env:\n  theirs"), "{err}");
    }

    /// SERVE-7: `status` lists each recorded server once, by its record,
    /// and a labelled container no record claims by its labels, never by
    /// its name.
    #[test]
    fn status_lists_records_then_unclaimed_labelled_containers() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        record(Scope::Local, "e", docker_serve(false));
        let _engine = container::test_engine::use_program("/usr/bin/true");
        let _answer = container::test_engine::answer_inspect(Ok(
            "id\tmorloc-serve-u-e\ttrue\tL\te\tlocal\nid2\tmorloc-serve-u7-e\tfalse\tM\tf\tlocal\n",
        ));
        // The fake engine answers as both engines; podman's rows repeat docker's.
        let listed: Vec<(String, String, String)> = running_servers()
            .into_iter()
            .filter(|c| !c.status.contains("podman"))
            .map(|c| (c.name, c.env, c.status))
            .collect();
        let row = |n: &str, e: &str, s: &str| (n.to_string(), e.to_string(), s.to_string());
        assert_eq!(
            listed,
            [
                row("morloc-serve-u-e", "e", "running (docker)"),
                row("morloc-serve-u7-e", "f", "exited (docker, no record: morloc-serve-u7-e)"),
            ]
        );
        record(Scope::Local, "f", docker_serve(false));
        std::fs::write(cfg::env_serve_runtime_path(Scope::Local, "f"), "{}").unwrap();
        let f: Vec<String> = running_servers()
            .into_iter()
            .filter(|c| c.env == "f" && !c.status.contains("podman"))
            .map(|c| c.status)
            .collect();
        assert_eq!(f, ["unknown (unreadable serve record)"]);
    }
}
