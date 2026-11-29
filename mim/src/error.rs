use thiserror::Error;

use crate::types::ContainerEngine;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ManagerError {
    #[error("Configuration not found: {0}")]
    ConfigNotFound(String),

    #[error("Permission denied: {0}")]
    ConfigPermissionDenied(String),

    #[error("Invalid configuration in {path}: {msg}")]
    ConfigParseError { path: String, msg: String },

    #[error("No default environment set. Run: mim new")]
    NoDefaultEnvironment,

    #[error("Environment not found: {0}")]
    EnvironmentNotFound(String),

    #[error("Environment error: {0}")]
    EnvError(String),

    #[error("{0}")]
    BackendUnsupported(String),


    #[error("No command specified. Provide a command after --, or use 'mim shell' for an interactive shell.")]
    NoCommand,

    #[error("No container engine found. Install podman or docker.")]
    EngineNotFound,

    #[error("Container engine ({engine}) failed with exit code {code}:\n{stderr}")]
    EngineError {
        engine: ContainerEngine,
        code: i32,
        stderr: String,
    },

    #[error("Freeze failed: {0}")]
    FreezeError(String),

    #[error("SELinux error: {0}")]
    SELinuxError(String),

    #[error("Doctor found problems")]
    DoctorFailed,

    /// A command run in an environment exited with this status; its own
    /// output said why, and mim exits with the same status.
    #[error("the command exited with status {0}")]
    ChildExited(i32),

    #[error("Error: an interactive shell requires a terminal (TTY).\nIf connecting over SSH, use: ssh -t <host> mim shell")]
    NoTerminal,
}

pub type Result<T> = std::result::Result<T, ManagerError>;

// The dependency kernel (`morloc-deps`) reports failures as `DepsError`; collapse
// them into the existing `EnvError` variant so `?` at kernel call sites converts
// transparently and existing `EnvError` match arms still catch them.
impl From<morloc_deps::error::DepsError> for ManagerError {
    fn from(e: morloc_deps::error::DepsError) -> Self {
        ManagerError::EnvError(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_command_renders() {
        let err = ManagerError::NoCommand;
        assert!(err.to_string().contains("No command"));
    }

    #[test]
    fn no_default_environment_suggests_new() {
        let err = ManagerError::NoDefaultEnvironment;
        assert!(err.to_string().contains("new"));
    }

    #[test]
    fn config_permission_denied_mentions_permissions() {
        let err = ManagerError::ConfigPermissionDenied("/etc/morloc/config.json".to_string());
        assert!(err.to_string().contains("Permission"));
    }

    #[test]
    fn freeze_error_renders() {
        let err = ManagerError::FreezeError("tar error".to_string());
        assert!(err.to_string().contains("Freeze failed"));
    }
}
