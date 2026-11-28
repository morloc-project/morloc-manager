//! Refusals of a setting the chosen backend or scope cannot carry out.

use crate::error::ManagerError;
use crate::dotfiles;

/// The error for `--system-packages-file` on a backend that has no image to bake
/// OS packages into (i.e. native). Mirrors `dotfiles_not_supported`.
pub(crate) fn system_package_not_supported() -> ManagerError {
    ManagerError::EnvError(
        "--system-packages-file applies only to container backends; the native \
         backend has no image to bake packages into. Use --conda-packages-file \
         for utilities on conda-forge."
            .to_string(),
    )
}

pub(crate) fn base_not_supported() -> ManagerError {
    ManagerError::EnvError(
        "--base applies only to container backends; the native backend has no image"
            .to_string(),
    )
}

/// The single rejection for `--mount-home` on a non-OCI backend: apptainer
/// mounts the host `$HOME` and native uses the real host home, so neither has an
/// env-owned home for a host directory to stand in for. Mirrors
/// `dotfiles_not_supported`.
pub(crate) fn mount_home_not_supported() -> ManagerError {
    ManagerError::EnvError(
        "--mount-home applies only to docker/podman environments; apptainer \
         inherits the host $HOME and the native backend uses your real home"
            .to_string(),
    )
}

pub(crate) fn flagfile_not_supported() -> ManagerError {
    ManagerError::EnvError(
        "--flagfile is a container-only option; the native backend has no \
         container engine to pass flags to"
            .to_string(),
    )
}

pub(crate) fn engine_arg_not_supported() -> ManagerError {
    ManagerError::EnvError(
        "--engine-arg / -x is a container-only option; the native backend has no \
         container engine to pass flags to"
            .to_string(),
    )
}

/// The single rejection for `--shm-size` on a non-OCI backend: only docker and
/// podman give a container its own `/dev/shm`; apptainer shares the host's and
/// the native backend runs on it directly, so there is no size to set.
pub(crate) fn shm_size_not_supported() -> ManagerError {
    ManagerError::EnvError(
        "--shm-size applies only to docker/podman environments; apptainer shares \
         the host /dev/shm and the native backend uses it directly"
            .to_string(),
    )
}

/// The single rejection for `--dotfiles` on a non-OCI backend. Lives in the
/// dotfiles module with the code that enforces it; re-exported here because the
/// `new` guards reject before they ever reach a copy.
pub(crate) fn dotfiles_not_supported() -> ManagerError {
    dotfiles::not_supported()
}

/// Rejection for `--dev` with a non-OCI backend (native or apptainer): a dev env's
/// tooling (a container image with a baked toolchain, plus the pixi env) is
/// provisioned only with docker/podman. One source of truth for every dev path.
pub(crate) fn dev_requires_oci() -> ManagerError {
    ManagerError::EnvError(
        "--dev requires a docker or podman backend; the native and apptainer \
         backends cannot provision an isolated dev toolchain from a source tree"
            .to_string(),
    )
}

/// Rejection for `--dev --system`: a dev env points at one user's host source
/// checkout, so it is local-scope only. Shared by both `new` paths.
pub(crate) fn dev_is_local_scope_only() -> ManagerError {
    ManagerError::EnvError(
        "dev environments are local-scope only; --system is not allowed with --dev"
            .to_string(),
    )
}
