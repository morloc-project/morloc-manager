//! Refusals of a setting the chosen backend or scope cannot carry out. Which
//! backend takes which setting is decided here once, for every command that
//! takes one.

use crate::error::{ManagerError, Result};
use crate::types::{Backend, ContainerEngine};
use crate::{arch, dotfiles};

/// The kinds of backend a setting can depend on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Substrate {
    Native,
    /// Docker or Podman.
    Oci,
    Apptainer,
}

impl Substrate {
    pub(crate) fn of(backend: Backend) -> Substrate {
        match backend {
            Backend::Native => Substrate::Native,
            Backend::Container(engine) => Substrate::of_engine(engine),
        }
    }

    pub(crate) fn of_engine(engine: ContainerEngine) -> Substrate {
        if engine.is_oci() {
            Substrate::Oci
        } else {
            Substrate::Apptainer
        }
    }
}

/// A setting that not every backend can carry out.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Setting<'a> {
    SystemPackages,
    Dotfiles,
    MountHome,
    ShmSize,
    Base,
    /// A requested architecture. Apptainer builds for the host's only, which
    /// `arch::ContainerTarget::new` holds since it depends on the value.
    Arch,
    EngineArgs,
    Flagfile,
    SlurmBridge,
    Dev,
    /// Languages provisioned by a container install script, named.
    ScriptLangs(&'a [(String, String)]),
}

/// Refuse `setting` on `substrate` when it cannot carry it out.
pub(crate) fn refuse(substrate: Substrate, setting: Setting) -> Result<()> {
    let native = substrate == Substrate::Native;
    let oci = substrate == Substrate::Oci;
    let refusal = match setting {
        Setting::SystemPackages => native.then(system_package_not_supported),
        Setting::Base => native.then(base_not_supported),
        Setting::Arch => native.then(arch::arch_not_supported),
        Setting::EngineArgs => native.then(engine_arg_not_supported),
        Setting::Flagfile => native.then(flagfile_not_supported),
        Setting::SlurmBridge => native.then(slurm_bridge_not_supported),
        Setting::Dotfiles => (!oci).then(dotfiles::not_supported),
        Setting::MountHome => (!oci).then(mount_home_not_supported),
        Setting::ShmSize => (!oci).then(shm_size_not_supported),
        Setting::Dev => (!oci).then(dev_requires_oci),
        Setting::ScriptLangs(langs) => match langs.first() {
            Some((lang, _)) if !supports_script_langs(substrate) => Some(script_lang_not_supported(lang, substrate)),
            _ => None,
        },
    };
    match refusal {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Whether `substrate` provisions languages by a container install script.
pub(crate) fn supports_script_langs(substrate: Substrate) -> bool {
    substrate == Substrate::Oci
}

/// Whether `substrate` carries `setting`, for offering it at all.
pub(crate) fn supports(substrate: Substrate, setting: Setting) -> bool {
    refuse(substrate, setting).is_ok()
}

/// The backend-dependent settings a request makes. Every field is stated by
/// whoever builds one, so a new setting cannot be left unchecked.
pub(crate) struct Requested<'a> {
    pub system_packages: bool,
    pub dotfiles: bool,
    pub mount_home: bool,
    pub shm_size: bool,
    pub base: bool,
    pub arch: bool,
    pub engine_args: bool,
    pub flagfile: bool,
    pub slurm_bridge: bool,
    pub dev: bool,
    pub script_langs: &'a [(String, String)],
}

/// Refuse the first setting of `requested` that `substrate` cannot carry out.
pub(crate) fn check(substrate: Substrate, requested: &Requested) -> Result<()> {
    let Requested {
        system_packages,
        dotfiles,
        mount_home,
        shm_size,
        base,
        arch,
        engine_args,
        flagfile,
        slurm_bridge,
        dev,
        script_langs,
    } = *requested;
    let settings = [
        (dev, Setting::Dev),
        (system_packages, Setting::SystemPackages),
        (dotfiles, Setting::Dotfiles),
        (mount_home, Setting::MountHome),
        (shm_size, Setting::ShmSize),
        (base, Setting::Base),
        (arch, Setting::Arch),
        (engine_args, Setting::EngineArgs),
        (flagfile, Setting::Flagfile),
        (slurm_bridge, Setting::SlurmBridge),
        (!script_langs.is_empty(), Setting::ScriptLangs(script_langs)),
    ];
    for (requested, setting) in settings {
        if requested {
            refuse(substrate, setting)?;
        }
    }
    Ok(())
}

/// Rejection for `--dev --system`: a dev env points at one user's host source
/// checkout, so it is local-scope only.
pub(crate) fn dev_is_local_scope_only() -> ManagerError {
    ManagerError::EnvError(
        "dev environments are local-scope only; --system is not allowed with --dev"
            .to_string(),
    )
}

fn system_package_not_supported() -> ManagerError {
    ManagerError::EnvError(
        "--system-packages-file applies only to container backends; the native \
         backend has no image to bake packages into. Use --conda-packages-file \
         for utilities on conda-forge."
            .to_string(),
    )
}

fn base_not_supported() -> ManagerError {
    ManagerError::EnvError(
        "--base applies only to container backends; the native backend has no image"
            .to_string(),
    )
}

fn mount_home_not_supported() -> ManagerError {
    ManagerError::EnvError(
        "--mount-home applies only to docker/podman environments; apptainer \
         inherits the host $HOME and the native backend uses your real home"
            .to_string(),
    )
}

fn flagfile_not_supported() -> ManagerError {
    ManagerError::EnvError(
        "--flagfile is a container-only option; the native backend has no \
         container engine to pass flags to"
            .to_string(),
    )
}

fn engine_arg_not_supported() -> ManagerError {
    ManagerError::EnvError(
        "--engine-arg / -x is a container-only option; the native backend has no \
         container engine to pass flags to"
            .to_string(),
    )
}

fn slurm_bridge_not_supported() -> ManagerError {
    ManagerError::EnvError("--slurm-bridge is only supported on the container backend".to_string())
}

/// `--shm-size`: only docker and podman give a container its own `/dev/shm`;
/// apptainer shares the host's and the native backend runs on it directly, so
/// there is no size to set.
fn shm_size_not_supported() -> ManagerError {
    ManagerError::EnvError(
        "--shm-size applies only to docker/podman environments; apptainer shares \
         the host /dev/shm and the native backend uses it directly"
            .to_string(),
    )
}

/// `--dev`: a dev env's tooling (a container image with a baked toolchain,
/// plus the pixi env) is provisioned only with docker/podman.
fn dev_requires_oci() -> ManagerError {
    ManagerError::EnvError(
        "--dev requires a docker or podman backend; the native and apptainer \
         backends cannot provision an isolated dev toolchain from a source tree"
            .to_string(),
    )
}

fn script_lang_not_supported(lang: &str, substrate: Substrate) -> ManagerError {
    let backend = if substrate == Substrate::Native { "native" } else { "apptainer" };
    ManagerError::EnvError(format!(
        "language '{lang}' is provisioned by a container install script, which is only \
         supported on the docker/podman backends; provisioning it on the {backend} backend \
         is not yet implemented"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Which backend takes which setting, for every setting.
    #[test]
    fn each_setting_is_refused_exactly_where_its_backend_cannot_carry_it() {
        let langs = [("futhark".to_string(), "x".to_string())];
        let settings = [
            ("system packages", Setting::SystemPackages, [false, true, true]),
            ("base", Setting::Base, [false, true, true]),
            ("arch", Setting::Arch, [false, true, true]),
            ("engine args", Setting::EngineArgs, [false, true, true]),
            ("flagfile", Setting::Flagfile, [false, true, true]),
            ("slurm bridge", Setting::SlurmBridge, [false, true, true]),
            ("dotfiles", Setting::Dotfiles, [false, true, false]),
            ("mount home", Setting::MountHome, [false, true, false]),
            ("shm size", Setting::ShmSize, [false, true, false]),
            ("dev", Setting::Dev, [false, true, false]),
            ("script langs", Setting::ScriptLangs(&langs), [false, true, false]),
        ];
        for (what, setting, allowed) in settings {
            for (substrate, ok) in [Substrate::Native, Substrate::Oci, Substrate::Apptainer].into_iter().zip(allowed) {
                assert_eq!(refuse(substrate, setting).is_ok(), ok, "{what} on {substrate:?}");
            }
        }
        assert!(refuse(Substrate::Native, Setting::ScriptLangs(&[])).is_ok());
    }

    /// One request is refused for its first setting, in one order for every
    /// command.
    #[test]
    fn a_request_is_refused_for_its_first_unsupported_setting() {
        let requested = Requested {
            system_packages: true,
            dotfiles: false,
            mount_home: true,
            shm_size: false,
            base: true,
            arch: false,
            engine_args: false,
            flagfile: false,
            slurm_bridge: false,
            dev: false,
            script_langs: &[],
        };
        let err = check(Substrate::Native, &requested).unwrap_err();
        assert!(err.to_string().contains("--system-packages-file"), "{err}");
        let dev = Requested { dev: true, ..requested };
        let err = check(Substrate::Apptainer, &dev).unwrap_err();
        assert!(err.to_string().contains("--dev"), "{err}");
        let err = check(Substrate::Apptainer, &requested).unwrap_err();
        assert!(err.to_string().contains("--mount-home"), "{err}");
        assert!(check(Substrate::Oci, &requested).is_ok());
    }
}
