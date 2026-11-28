//! Capturing what a program needs by running the compiler inside the
//! environment, before anything is installed.

use crate::config as cfg;
use crate::error::{ManagerError, Result};
use crate::types::*;
use crate::envspec;
use crate::refusal::engine_arg_not_supported;
use crate::refusal::flagfile_not_supported;
use crate::runner::native::native_command;
use crate::runner::native::activation_path;
use crate::runner::native::apply_activation;
use crate::container::require_docker_socket;
use crate::container;
use crate::runner::in_container::work_mount_dir;
use crate::paths;
use crate::paths::dev_mounts;
use crate::selinux::volume_suffix;
use crate::selinux::detect_selinux;
use crate::config::flag_source;

/// Resolve a to-be-installed program's declared env requirements WITHOUT building
/// it, by running the frontend-only `morloc envspec` in the environment (host for
/// native, in a fresh container of the env image for the container backend) and
/// capturing its stdout. Running this BEFORE materialize is what lets a module's
/// package.yaml deps reach pixi ahead of the build.
pub(crate) fn capture_envspec(
    target: (String, Scope, EnvironmentConfig),
    envspec_target: &str,
    engine_args: Vec<String>,
    flagfile: Option<String>,
    verbose: bool,
) -> Result<envspec::EnvSpec> {
    let json = capture_in_env(
        target,
        vec![
            "morloc".to_string(),
            "envspec".to_string(),
            envspec_target.to_string(),
        ],
        engine_args,
        flagfile,
        verbose,
    )?;
    envspec::EnvSpec::from_json(&json).map_err(Into::into)
}

/// Run a command in the environment and CAPTURE its stdout, returning it as a
/// String. Unlike `run_in_env` (which streams stdio and, on a non-zero child
/// exit, calls `std::process::exit`), this returns a normal `Result`: a non-zero
/// exit becomes an `Err` carrying the child's stderr, so callers can recover and
/// the process is never killed from inside. The child's stderr is passed through
/// (native) / surfaced on failure (container), so diagnostics stay visible.
fn capture_in_env(
    target: (String, Scope, EnvironmentConfig),
    args: Vec<String>,
    engine_args: Vec<String>,
    flagfile: Option<String>,
    verbose: bool,
) -> Result<String> {
    let (name, scope, ec) = target;
    if ec.backend.is_native() {
        if !engine_args.is_empty() {
            return Err(engine_arg_not_supported());
        }
        if flagfile.is_some() {
            return Err(flagfile_not_supported());
        }
        native_capture_env(scope, &name, &args)
    } else {
        container_capture_env(scope, &name, &ec, &args, &engine_args, flagfile.as_deref(), verbose)
    }
}

/// Native capture: run the command on the host under the env's captured toolchain
/// activation, capturing stdout (the result) and stderr (surfaced on failure so
/// diagnostics stay visible and are inspectable by the caller).
fn native_capture_env(scope: Scope, name: &str, args: &[String]) -> Result<String> {
    let runtime = cfg::read_native_runtime(scope, name).map_err(|_| {
        ManagerError::EnvError(format!(
            "native environment '{name}' has not been materialized. \
             Run 'mim update --env {name}' to provision its toolchain."
        ))
    })?;
    let data_dir = cfg::env_data_dir(scope, name);
    // Preserve the caller's cwd: the envspec target is a cwd-relative source path.
    let cwd = std::env::current_dir().unwrap_or_else(|_| data_dir.clone());
    let mut cmd = native_capture_command(&runtime, &data_dir, &cwd, args)?;
    let out = cmd
        .output()
        .map_err(|e| ManagerError::EnvError(format!("failed to run command on host: {e}")))?;
    if !out.status.success() {
        return Err(ManagerError::EnvError(format!(
            "resolving requirements failed in native environment '{name}':\n{}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The host command an envspec capture runs. The captured program is a
/// conda/glibc ELF (`morloc envspec`), so on NixOS it needs the env's FHS
/// sandbox for its loader exactly as `run` does.
fn native_capture_command(
    runtime: &NativeRuntime,
    data_dir: &std::path::Path,
    cwd: &std::path::Path,
    args: &[String],
) -> Result<std::process::Command> {
    let (program, rest) = args.split_first().ok_or(ManagerError::NoCommand)?;
    let rest_os: Vec<std::ffi::OsString> =
        rest.iter().map(std::ffi::OsString::from).collect();
    let mut cmd = native_command(
        runtime.fhs_wrapper.as_deref(),
        std::path::Path::new(program),
        &rest_os,
        cwd,
        activation_path(&runtime.activation_env),
    );
    apply_activation(&mut cmd, &runtime.activation_env);
    cmd.env("MORLOC_HOME", data_dir.to_string_lossy().to_string());
    Ok(cmd)
}

/// Container capture: run the command in a fresh, removed-after container of the
/// env image (state + cwd mounted, env's engine flags applied), capturing stdout.
fn container_capture_env(
    scope: Scope,
    name: &str,
    ec: &EnvironmentConfig,
    args: &[String],
    engine_args: &[String],
    flagfile: Option<&str>,
    verbose: bool,
) -> Result<String> {
    let engine = ec.engine()?;
    let image = ec.active_image().to_string();
    require_docker_socket(engine)?;
    if !container::image_exists_locally(engine, &image) {
        return Err(ManagerError::EnvError(format!(
            "Image '{image}' not found. Run 'mim update --env {name}' to build it."
        )));
    }
    let data_dir = cfg::env_data_dir(scope, name);
    let v_data_dir = data_dir.to_string_lossy().to_string();
    let cwd = work_mount_dir()?;
    let mut extra_flags = flag_source(scope, name, flagfile)?.materialize(Phase::Run, engine);
    extra_flags.extend(engine_args.iter().cloned());
    let suffix = volume_suffix(detect_selinux());
    let cfg = capture_config(ec, &image, &v_data_dir, cwd, suffix, extra_flags, args)?;

    if verbose {
        eprintln!("[mim] capturing in {}: {}", engine.name(), args.join(" "));
    }
    let (status, stdout, stderr) = container::container_run_quiet(engine, &cfg)?;
    if !status.success() {
        return Err(ManagerError::EnvError(format!(
            "resolving requirements in the container failed:\n{}",
            stderr.trim()
        )));
    }
    Ok(stdout)
}

/// The container an envspec capture launches.
fn capture_config(
    ec: &EnvironmentConfig,
    image: &str,
    v_data_dir: &str,
    cwd: String,
    suffix: &str,
    extra_flags: Vec<String>,
    args: &[String],
) -> Result<container::RunConfig> {
    // HOME lives under the mounted state (oci_base_env); make it on the host side
    // so writes do not hit ENOENT.
    let _ = cfg::ensure_env_home(v_data_dir);

    let mut cfg = container::RunConfig::new(image);
    cfg.remove_after = true;
    let mut mounts = vec![
        (v_data_dir.to_string(), paths::CONTAINER_MORLOC_STATE.to_string()),
        (cwd, paths::CONTAINER_WORK.to_string()),
    ];
    // A dev env's compiler is not baked into the image; it lives in the mounted
    // dev-bin dir, so capture must mount it like run/serve.
    if ec.dev.is_some() {
        mounts.extend(dev_mounts(v_data_dir));
    }
    mounts.extend(paths::home_mount(ec.mount_home.as_deref())?);
    cfg.bind_mounts = mounts;
    cfg.env = paths::oci_base_env(paths::CONTAINER_MORLOC_HOME);
    cfg.command = Some(args.to_vec());
    cfg.work_dir = Some(paths::CONTAINER_WORK.to_string());
    cfg.selinux_suffix = suffix.to_string();
    cfg.shm_size = Some(ec.shm_size.clone());
    cfg.platform = ec.oci_arch()?;
    cfg.extra_flags = extra_flags;
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The host command a native envspec capture runs.
    #[test]
    fn native_capture_launch_is_unchanged() {
        use crate::test_fixtures::{command_text, native_runtime};
        let data = tempfile::tempdir().unwrap();
        let args: Vec<String> = ["morloc", "envspec", "x.loc"].iter().map(|s| s.to_string()).collect();
        let cmd = native_capture_command(&native_runtime(None), data.path(), std::path::Path::new("/home/u/proj"), &args)
            .unwrap();
        crate::testsupport::golden("launch/native-capture.txt", &command_text(&cmd, data.path()));
    }
    use crate::test_fixtures::argv_text;

    /// The container an envspec capture launches, per engine.
    #[test]
    fn capture_launches_are_unchanged() {
        let data = tempfile::tempdir().unwrap();
        let d = data.path().to_string_lossy().to_string();
        let args: Vec<String> = ["morloc", "envspec", "x.loc"].iter().map(|s| s.to_string()).collect();
        let flags: Vec<String> = ["-e", "A=flag"].iter().map(|s| s.to_string()).collect();
        let mut out = String::new();
        for engine in [ContainerEngine::Podman, ContainerEngine::Docker, ContainerEngine::Apptainer] {
            let mut ec = EnvironmentConfig::new_backend(
                "e".to_string(), Backend::Container(engine), "base:1".to_string(), None, None, Vec::new(), Vec::new(),
            );
            ec.arch = Some(crate::arch::Arch::X86_64);
            let cfg = capture_config(&ec, "img:1", &d, "/home/u/proj".to_string(), ":z", flags.clone(), &args).unwrap();
            out.push_str(&format!("== {}\n{}\n\n", engine.name(), argv_text(engine, &cfg, data.path())));
        }
        crate::testsupport::golden("launch/capture.txt", &out);
    }
}
