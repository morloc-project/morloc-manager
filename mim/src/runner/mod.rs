//! Execution seam between the manager and an environment's execution substrate.
//!
//! A `Runner` executes commands against a materialized environment. The two
//! implementors differ only in isolation + substrate: `ContainerRunner` runs
//! inside an OCI/Apptainer container; `NativeRunner` runs directly on the host
//! against a provisioned toolchain. Both consume the same backend-neutral
//! `RunRequest`, which is what keeps the seam honest -- container-only inputs
//! (engine flags, images, shm-size, SELinux relabeling) live behind the
//! container implementation, not in the shared request.

pub mod in_container;
pub mod native;

use crate::environment;
use crate::error::Result;
use crate::types::{Backend, EnvironmentConfig, Phase, Scope};
use crate::types::ContainerEngine;

/// An environment resolved to its name, scope, and on-disk config.
pub struct ResolvedEnv {
    pub name: String,
    pub scope: Scope,
    pub ec: EnvironmentConfig,
}

/// A backend-neutral request to execute a command against an environment.
/// `engine_args` and `slurm_bridge` are container-only; the native backend
/// rejects them rather than silently dropping them.
pub struct RunRequest {
    pub verbose: bool,
    pub shell: bool,
    pub args: Vec<String>,
    pub user_env: Vec<(String, String)>,
    pub engine_args: Vec<String>,
    /// A flag file to use in place of the environment's env.flags.yaml for
    /// this invocation (`--flagfile`); the persisted file is untouched.
    pub flagfile: Option<String>,
    pub phase: Phase,
    pub slurm_bridge: bool,
}

/// The execution substrate for an environment.
///
/// Note: `stop`/`logs`/`status` are deliberately NOT on this trait -- they must
/// dispatch on the *stored launch handle* (which knows its own engine/pid), not
/// on the environment's current backend, so a migrated or dual-launched serve is
/// never stranded. Only `run` and `serve` (fresh launches, keyed on the env's
/// backend) belong here.
pub trait Runner {
    /// Execute a command against the environment, streaming stdio through and
    /// propagating the child's exit code.
    fn run(&self, env: &ResolvedEnv, req: &RunRequest) -> Result<()>;

    /// Launch a serve (the shared orchestration -- spec, port, token, record --
    /// lives in the `start` handler; this only launches + tracks the process).
    fn serve(&self, env: &ResolvedEnv, req: &crate::serve::plan::ServeRequest) -> Result<crate::serve::plan::ServeOutcome>;
}

pub struct ContainerRunner;
pub struct NativeRunner;

impl Runner for ContainerRunner {
    fn run(&self, env: &ResolvedEnv, req: &RunRequest) -> Result<()> {
        in_container::container_run_env(env, req)
    }
    fn serve(&self, env: &ResolvedEnv, req: &crate::serve::plan::ServeRequest) -> Result<crate::serve::plan::ServeOutcome> {
        in_container::container_serve(env, req)
    }
}

impl Runner for NativeRunner {
    fn run(&self, env: &ResolvedEnv, req: &RunRequest) -> Result<()> {
        native::native_run_env(env, req)
    }
    fn serve(&self, env: &ResolvedEnv, req: &crate::serve::plan::ServeRequest) -> Result<crate::serve::plan::ServeOutcome> {
        native::native_serve_launch(env, req)
    }
}

/// Select the execution substrate for an environment from its backend.
pub fn runner_for(ec: &EnvironmentConfig) -> Box<dyn Runner> {
    match ec.backend {
        Backend::Container(_) => Box::new(ContainerRunner),
        Backend::Native => Box::new(NativeRunner),
    }
}

/// Resolve the target environment (the active one when `target` is `None`) and
/// execute the request through its backend's Runner.
pub fn run_in_env(
    target: Option<(String, Scope, EnvironmentConfig)>,
    req: RunRequest,
) -> Result<()> {
    let (name, scope, ec) = match target {
        Some(t) => t,
        None => environment::resolve_default_environment()?,
    };
    let env = ResolvedEnv { name, scope, ec };
    runner_for(&env.ec).run(&env, &req)
}

/// The status `run` uses for a failure of the engine itself: 125 for docker
/// and podman, 255 for apptainer.
pub(crate) fn engine_failure_status(engine: ContainerEngine) -> i32 {
    if engine.is_oci() { 125 } else { 255 }
}

/// RUN-3: the status a command ended with, in the shell's convention: its
/// exit code, or 128 + n when signal n killed it.
pub(crate) fn command_exit_code(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

/// RUN-3: the status of a command run in a container, or `None` when the
/// engine itself failed. Every other status, including 126, 127 and 128 + n,
/// belongs to the command.
pub(crate) fn container_command_status(engine: ContainerEngine, status: std::process::ExitStatus) -> Option<i32> {
    match status.code() {
        Some(c) if c == engine_failure_status(engine) => None,
        _ => Some(command_exit_code(status)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RUN-3: only the engine's own failure status is the engine's; a
    /// command's 126, 127 or signal death passes through as its status.
    #[test]
    fn a_command_status_is_never_taken_for_an_engine_error() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;
        let exited = |c: i32| ExitStatus::from_raw(c << 8);
        assert_eq!(container_command_status(ContainerEngine::Podman, exited(1)), Some(1));
        assert_eq!(container_command_status(ContainerEngine::Podman, exited(126)), Some(126));
        assert_eq!(container_command_status(ContainerEngine::Podman, exited(127)), Some(127));
        assert_eq!(container_command_status(ContainerEngine::Podman, exited(130)), Some(130));
        assert_eq!(container_command_status(ContainerEngine::Podman, exited(141)), Some(141));
        assert_eq!(container_command_status(ContainerEngine::Podman, exited(125)), None);
        assert_eq!(command_exit_code(ExitStatus::from_raw(15)), 143);
        assert_eq!(container_command_status(ContainerEngine::Apptainer, exited(255)), None);
        assert_eq!(container_command_status(ContainerEngine::Apptainer, exited(125)), Some(125));
    }
}
