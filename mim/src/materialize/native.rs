//! Building a native environment on the host: its solved toolchain and its
//! runtime and language bindings.

use crate::config as cfg;
use std::process::Command;

use crate::error::{ManagerError, Result};
use crate::types::*;
use crate::runner::native::native_command;
use crate::runner::native::activation_path;
use crate::runner::native::apply_activation;
use crate::envagent;
use crate::provision;
use crate::requirements::resolve_env_requirements;
use crate::materialize::store::prime_requirements_store;
use crate::materialize::image::cache_key;
use crate::cert;
use crate::materialize::materialized_marker;
use crate::serve::state::refuse_unless_absent;
use crate::serve::state::serve_handle_probe;
use crate::hostprobe;
use crate::fhs;
use crate::requirements::adopt_pulled_runtimes;
use crate::requirements::check_runtime_bindings;
use crate::materialize::store::record_abi_lock_or_warn;
use crate::pixi;
use crate::casefold;
use crate::envstore;
use crate::envspec;

/// Run `morloc init` on the host to build the environment's language shims into
/// its own MORLOC_HOME, against the pixi toolchain (on PATH via the activation
/// env-map) and the provisioned compiler + Rust source.
fn run_native_morloc_init(
    morloc_bin: &std::path::Path,
    env_dir: &std::path::Path,
    runtime_dir: &std::path::Path,
    activation: &[(String, String)],
    fhs_wrapper: Option<&str>,
    verbose: bool,
) -> Result<()> {
    let mut cmd = native_init_command(morloc_bin, env_dir, runtime_dir, activation, fhs_wrapper, verbose);
    let status = cmd
        .status()
        .map_err(|e| ManagerError::EnvError(format!("could not run morloc init: {e}")))?;
    if !status.success() {
        return Err(ManagerError::EnvError(
            "morloc init failed while provisioning the native environment".to_string(),
        ));
    }
    Ok(())
}

/// IFC-10: the compiler's `morloc init --check` report for a native
/// environment, run in init's sandbox, with its activation and home.
fn native_bindings_check(
    morloc_bin: &std::path::Path,
    env_dir: &std::path::Path,
    activation: &[(String, String)],
    fhs_wrapper: Option<&str>,
) -> Result<String> {
    let out = native_bindings_check_command(morloc_bin, env_dir, activation, fhs_wrapper)
        .output()
        .map_err(|e| ManagerError::EnvError(format!("could not run morloc init --check: {e}")))?;
    if !out.status.success() {
        return Err(ManagerError::EnvError(format!(
            "morloc init --check failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn native_bindings_check_command(
    morloc_bin: &std::path::Path,
    env_dir: &std::path::Path,
    activation: &[(String, String)],
    fhs_wrapper: Option<&str>,
) -> Command {
    let args: Vec<std::ffi::OsString> = vec!["init".into(), "--check".into()];
    let mut cmd = native_command(fhs_wrapper, morloc_bin, &args, env_dir, activation_path(activation));
    apply_activation(&mut cmd, activation);
    cmd.env("MORLOC_HOME", env_dir);
    cmd
}

fn native_init_command(
    morloc_bin: &std::path::Path,
    env_dir: &std::path::Path,
    runtime_dir: &std::path::Path,
    activation: &[(String, String)],
    fhs_wrapper: Option<&str>,
    verbose: bool,
) -> Command {
    // init execs the conda toolchain (gcc/cargo/python) to build libmorloc.so +
    // morloc-nexus + shims, so on NixOS it must run inside the FHS sandbox.
    let mut args: Vec<std::ffi::OsString> = vec!["init".into(), "-f".into()];
    if !verbose {
        args.push("-q".into());
    }
    let mut cmd = native_command(fhs_wrapper, morloc_bin, &args, env_dir, activation_path(activation));
    apply_activation(&mut cmd, activation);
    cmd.env("MORLOC_HOME", env_dir);
    // Build shims in STRICT conda mode: select ONLY tools from the env's conda
    // prefix (never a stray host python/R on PATH), so a shim is ABI-coherent with
    // the env's interpreter, and a build failure aborts init loudly. The activation
    // sets CONDA_PREFIX, which strict mode requires.
    cmd.env(envagent::ENV_STRICT_CONDA, "1");
    // init builds libmorloc.so + morloc-nexus from source with the env toolchain;
    // point it at the Rust workspace bundled in the provisioned runtime.
    cmd.env("MORLOC_RUNTIME_DIR", provision::runtime_src_dir(runtime_dir));
    // PROV-5: link nothing into the user's own bin directory; the env's bin/
    // is on PATH in every run.
    cmd.env("MORLOC_BIN_LINK_DIR", "");
    cmd
}

/// Materialize a native environment: solve its pixi toolchain, capture the
/// activation env-map, provision the morloc compiler + Rust source, run `morloc init` on
/// the host, and persist the native runtime record. The toolchain is the union
/// of the installed programs' requirements (`program_specs`) and the user's
/// `--lang` pins. Re-solving is skipped when the rendered manifest is unchanged
/// from a prior materialization (avoids a redundant solve on every `update`).
pub(crate) fn materialize_native_env(
    lock: &envstore::EnvLock,
    scope: Scope,
    name: &str,
    program_specs: &[envspec::EnvSpec],
    lang_pins: &[(String, Option<String>)],
    conda_packages: &[String],
    requested_version: Option<&str>,
    local_runtime: Option<&std::path::Path>,
    verbose: bool,
) -> Result<String> {
    // Native runs on the host, so the compiler executes there -- no engine needed.
    // Native: the compiler runs on the host, so the base image is unused (it only
    // matters for the container lang-support fallback, which native never hits).
    let trust = provision::Trust::for_env(scope, name);
    let mut req = resolve_env_requirements(
        &trust, scope, program_specs, lang_pins, conda_packages, None, requested_version, local_runtime, CONTAINER_BASE_IMAGE,
    )?;

    // Phase 1 of the impurity gate: a fast reject on host/vcpkg system deps that
    // conda cannot provide (the pixi solve below is the accurate phase 2).
    let blockers: Vec<String> = req.specs.iter().flat_map(|s| s.native_blockers()).collect();
    if !blockers.is_empty() {
        return Err(ManagerError::EnvError(format!(
            "this environment cannot be built on the native backend:\n  {}",
            blockers.join("\n  ")
        )));
    }

    let env_dir = cfg::env_data_dir(scope, name);
    // The conda prefix lives under this root and its activation feeds
    // CFLAGS/CXXFLAGS, which every C build tool word-splits.
    cfg::reject_whitespace_root(&env_dir)?;
    prime_requirements_store(lock, &env_dir, req.lang_spec.as_ref(), conda_packages)?;
    let pixi_dir = env_dir.join("pixi");
    let manifest = pixi::render_manifest(&req.requirements);

    // Solve cache: compare against the last SUCCESSFULLY materialized manifest (a
    // marker written only after init completes), NOT the working pixi.toml. Using
    // a success marker avoids a poisoned skip -- a failed solve leaves a new
    // pixi.toml on disk, but the marker still reflects the last good build, so the
    // rebuild is not falsely skipped on retry.
    let key = format!(
        "{}{}",
        cache_key(&pixi::requirement_digest(&req.requirements), &req.morloc_bin, &[]),
        cert::cache_fragment_for_env(scope, name),
    );
    let marker = materialized_marker(scope, name, true);
    let unchanged = std::fs::read_to_string(&marker)
        .map(|prev| prev == key)
        .unwrap_or(false);
    let reusable = cfg::read_native_runtime(scope, name).is_ok_and(|r| {
        !r.stale_capture && morloc_deps::pixi::compilers_outside_prefix(&r.activation_env).is_empty()
    });
    if unchanged && reusable {
        eprintln!("Native toolchain is up to date (requirements unchanged).");
        return Ok(req.version);
    }

    // Requirements changed -> `morloc init` below rebuilds and cp/links over the
    // env's morloc-nexus + libmorloc.so. Refuse if a serve is live: overwriting a
    // running executable fails with ETXTBSY and corrupts the live runtime.
    if let Some(rt) = cfg::read_serve_runtime(scope, name) {
        if let Some(handle) = &rt.handle {
            refuse_unless_absent(
                serve_handle_probe(handle),
                format!(
                    "Cannot re-materialize native environment '{name}' while it is being \
                     served: `morloc init` would overwrite the running runtime. \
                     Run 'mim stop --env {name}' first."
                ),
            )?;
        }
    }

    // On a host without a standard FHS (NixOS) build the shared FHS sandbox now;
    // the solve, activation capture, and `morloc init` below all run conda ELFs
    // that need the loader it supplies. `None` on glibc-FHS Linux / macOS.
    let fhs_wrapper: Option<std::path::PathBuf> = if hostprobe::fhs_required() {
        Some(fhs::ensure_fhs_wrapper(&provision::Trust::for_env(scope, name), scope)?)
    } else {
        None
    };
    let fhs = fhs_wrapper.as_deref();

    pixi::write_manifest(&pixi_dir, &manifest)?;
    let pixi_bin = provision::provision_pixi(&provision::Trust::for_env(scope, name), scope)?;
    // Behind a TLS-inspection firewall, point the pixi solve at the env's
    // materialized CA bundle (host bundle = corp certs + public roots).
    let ssl_cert = cert::host_bundle_if_present(scope, name);
    eprintln!("Solving native toolchain with pixi (this may take a few minutes)...");
    pixi::solve(&pixi_dir, &pixi_bin, ssl_cert.as_deref(), fhs)?;
    if let Some((specs, lang_spec, requirements)) = adopt_pulled_runtimes(
        &pixi_dir, &hostprobe::probe_host().platform, &req.version, &req.support, &req.specs,
        program_specs, lang_pins, conda_packages,
    )? {
        req.specs = specs;
        req.lang_spec = lang_spec;
        req.requirements = requirements;
        pixi::write_manifest(&pixi_dir, &pixi::render_manifest(&req.requirements))?;
        pixi::solve(&pixi_dir, &pixi_bin, ssl_cert.as_deref(), fhs)?;
    }
    // A filesystem that folds letter case (the macOS default) merges conda files
    // whose names differ only in case, leaving a header holding another header's
    // contents. Refuse the prefix before anything is compiled against it.
    casefold::check_pixi_dir(&pixi_dir)?;
    let mut activation = pixi::capture_activation(&pixi_dir, &pixi_bin, ssl_cert.as_deref(), fhs)?;
    // Persist the CA env vars into the env's run environment so a later
    // `morloc make` (its uv/pip and any runtime egress) also trusts the CA.
    if let Some(host) = &ssl_cert {
        for (k, v) in cert::host_env_pairs(host) {
            activation.retain(|(kk, _)| kk != &k);
            activation.push((k, v));
        }
    }
    // Expose the env's own bin (nexus + installed program launchers) and the
    // provisioned runtime (the morloc compiler) on PATH, so `run -- <program>`
    // and `run -- morloc ...` resolve inside the env alongside the conda toolchain.
    prepend_to_path(&mut activation, &[env_dir.join("bin"), req.runtime_dir.clone()]);

    run_native_morloc_init(
        &req.morloc_bin,
        &env_dir,
        &req.runtime_dir,
        &activation,
        fhs_wrapper.as_ref().map(|p| p.to_string_lossy()).as_deref(),
        verbose,
    )?;
    let report = if req.support.bindings_check >= 1 {
        match native_bindings_check(
            &req.morloc_bin,
            &env_dir,
            &activation,
            fhs_wrapper.as_ref().map(|p| p.to_string_lossy()).as_deref(),
        ) {
            Ok(text) => Some(text),
            Err(e) => {
                eprintln!("Warning: {e}; checking the bindings without the compiler");
                None
            }
        }
    } else {
        None
    };
    check_runtime_bindings(name, &env_dir, &pixi_dir, report.as_deref())?;

    // Pin the interpreter minors the shims were just built against (see
    // record_abi_lock_or_warn). The env's pixi dir is the EnvContext default.
    record_abi_lock_or_warn(&env_dir, name, &req.version, &req.support);

    cfg::write_native_runtime(
        scope,
        name,
        &NativeRuntime {
            activation_env: activation,
            manager_version: Some(env!("CARGO_PKG_VERSION").to_string()),
            morloc_bin: Some(req.morloc_bin.clone()),
            fhs_wrapper: fhs_wrapper.as_ref().map(|p| p.to_string_lossy().into_owned()),
            stale_capture: false,
        },
    )?;
    // Record the cache key (manifest + compiler identity) as successfully
    // materialized, written only now that the solve + init have succeeded.
    let _ = std::fs::write(&marker, &key);
    Ok(req.version)
}

/// Prepend `dirs` (in order) to the `PATH` entry of an activation env-map,
/// inserting a `PATH` entry if none exists.
fn prepend_to_path(activation: &mut Vec<(String, String)>, dirs: &[std::path::PathBuf]) {
    let prefix = dirs
        .iter()
        .map(|d| d.to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join(":");
    if prefix.is_empty() {
        return;
    }
    for (k, v) in activation.iter_mut() {
        if k == "PATH" {
            *v = format!("{prefix}:{v}");
            return;
        }
    }
    activation.push(("PATH".to_string(), prefix));
}

#[cfg(test)]
mod tests {
    use super::*;
    /// PROV-5, IFC-10: the host commands that build a native environment's
    /// runtime and ask whether its bindings are current.
    #[test]
    fn native_build_launches_are_unchanged() {
        use crate::test_fixtures::{command_text, native_runtime};
        let data = tempfile::tempdir().unwrap();
        let rt = native_runtime(None);
        let bin = std::path::Path::new("/prefix/bin/morloc");
        let runtime_dir = data.path().join("runtimes/0.1.0");
        let mut out = String::new();
        for verbose in [false, true] {
            let cmd = native_init_command(bin, data.path(), &runtime_dir, &rt.activation_env, None, verbose);
            out.push_str(&format!("== init (verbose {verbose})\n{}\n", command_text(&cmd, data.path())));
        }
        let cmd = native_bindings_check_command(bin, data.path(), &rt.activation_env, Some("/nix/fhs"));
        out.push_str(&format!("== bindings check in an FHS sandbox\n{}\n", command_text(&cmd, data.path())));
        crate::testsupport::golden("launch/native-build.txt", &out);
    }

    /// PROV-5: the native `morloc init` is told not to link binaries into the
    /// user's own bin directory (the compiler's default when unset).
    #[test]
    fn native_init_links_nothing_outside_the_environment() {
        let tmp = tempfile::tempdir().unwrap();
        let cmd = native_init_command(std::path::Path::new("morloc"), tmp.path(), tmp.path(), &[], None, false);
        let link = cmd
            .get_envs()
            .find(|(k, _)| *k == "MORLOC_BIN_LINK_DIR")
            .and_then(|(_, v)| v.map(|v| v.to_os_string()));
        assert_eq!(link.as_deref(), Some(std::ffi::OsStr::new("")));
    }
}
