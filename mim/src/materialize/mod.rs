//! Building an environment and rebuilding it: whether it is built, in the
//! layout this mim reads; rebuilding after a change, resetting for `--reinit`,
//! and refusing a version move its installed modules cannot follow.

pub mod image;
pub mod native;
pub mod store;

use crate::error::{ManagerError, Result};
use crate::envstore;
use crate::types::Scope;
use crate::config as cfg;
use crate::paths::CONTAINER_BUILD_SUBDIR;
use crate::types::EnvironmentConfig;
use crate::serve::state::require_not_serving;
use crate::types::ContainerEngine;
use crate::paths;
use crate::container;
use crate::localdeps;
use crate::materialize::store::gather_env_specs;
use crate::provision;
use crate::materialize::image::build_dev_container_image;
use crate::types::Version;
use crate::materialize::native::materialize_native_env;
use crate::materialize::image::build_requirement_derived_image;
use crate::envspec;
use crate::constraint;
use crate::provision::resolve_stdlib_version;
use crate::runtime_source::stage_dev_agent;
use crate::runtime_source::resolve_local_runtime;
use crate::freeze;
use crate::provision::resolve_target_version;

/// Whether a mounted half was actually populated. An empty directory is the
/// shadow that an unmounted or never-installed half leaves behind, which is
/// exactly what must not be mistaken for a provisioned one.
pub(crate) fn is_populated(p: &std::path::Path) -> bool {
    std::fs::read_dir(p).map(|mut d| d.next().is_some()).unwrap_or(false)
}

/// The refusal for an environment whose conda prefix is still on the host,
/// where an older mim kept it and this one no longer looks. Such an environment
/// is provisioned, just into a layout that is no longer read, so it needs a
/// re-provision rather than the first one it never had.
///
/// `None` when no prefix is there, which is an environment that genuinely was
/// never provisioned.
fn older_layout_error(v_data_dir: &str, pixi_dir: &std::path::Path) -> Option<ManagerError> {
    let prefix = morloc_deps::abi::conda_prefix(pixi_dir);
    if !is_populated(&prefix.join("conda-meta")) {
        return None;
    }
    let env_name = std::path::Path::new(v_data_dir)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "<env>".to_string());
    Some(ManagerError::EnvError(format!(
        "environment at '{v_data_dir}' was provisioned by an older mim than the one \
         running, and the two disagree about where its conda toolchain lives: the older \
         mim solved it onto the host at '{}', while this one keeps it in a container \
         volume, which for this environment is empty. Nothing is damaged; the toolchain \
         has to be installed again for the current layout:\n  mim update --env {env_name}\n\
         That reinstalls it from the environment's existing lock, after which the prefix \
         left on the host is unused and can be deleted.",
        prefix.display()
    )))
}

/// Refuse to launch against an environment whose mounted halves were never
/// materialized.
///
/// A pliable container env is an image plus three host-side pieces: mutable
/// state, the morloc runtime (MORLOC_HOME), and the conda toolchain (`/env`).
/// Mounting a source that does not exist shadows the image with an empty
/// directory, and the process then fails somewhere deep with no hint of the
/// cause; refusing here names the missing half instead.
///
/// The toolchain is checked through its record mirror rather than the project
/// dir, because the solved prefix is an engine volume: the project dir holds a
/// manifest from the moment one is rendered, whereas materialize writes the
/// mirror only once the prefix is installed.
///
/// An environment provisioned before the prefix moved off the host has no
/// mirror, and is refused here for a different reason than a missing install:
/// it holds a solved prefix, just at a path this mim no longer mounts, so it
/// gets a refusal that names the layout change rather than one that sends its
/// owner looking for an install that failed.
///
/// `runtime_may_be_empty` covers the two launches that legitimately precede a
/// runtime: `morloc init` itself, which is what writes it, and a dev env, whose
/// developer builds it from the source tree.
pub(crate) fn require_materialized(v_data_dir: &str, runtime_may_be_empty: bool) -> Result<()> {
    let root = std::path::Path::new(v_data_dir);
    let pixi_dir = root.join("pixi");
    let pixi_src = pixi_dir.join(morloc_deps::abi::CONDA_META_MIRROR);
    if !is_populated(&pixi_src) {
        if let Some(err) = older_layout_error(v_data_dir, &pixi_dir) {
            return Err(err);
        }
    }
    let runtime_src = root.join("runtime");
    let mut required: Vec<(&std::path::Path, &str)> =
        vec![(pixi_src.as_path(), "conda toolchain (/env)")];
    if !runtime_may_be_empty {
        required.push((runtime_src.as_path(), "morloc runtime (MORLOC_HOME)"));
    }
    for (src, what) in required {
        if !is_populated(src) {
            return Err(ManagerError::EnvError(format!(
                "environment at '{v_data_dir}' is not materialized: its {what} is missing \
                 at '{}'. Provision it first with 'mim update --env <env>', or recreate \
                 the environment without --no-init.",
                src.display()
            )));
        }
    }
    Ok(())
}

/// The single source of truth for an environment's `materialized.toml` success
/// marker path, per backend: `<data-dir>/pixi/materialized.toml` for native,
/// `<data-dir>/container-build/materialized.toml` for a container. The writers
/// and the `--force` cleaner both derive it here so they cannot drift.
pub(crate) fn materialized_marker(scope: Scope, name: &str, is_native: bool) -> Result<std::path::PathBuf> {
    let data_dir = cfg::env_data_dir(scope, name)?;
    Ok(if is_native {
        data_dir.join("pixi").join("materialized.toml")
    } else {
        data_dir.join(CONTAINER_BUILD_SUBDIR).join("materialized.toml")
    })
}

/// The engine flags for one invocation: the environment's persisted
/// `<phase>.all ++ <phase>.<engine>` from its flag file, then the one-shot
/// `-x` flags, which come last so they win where the engine takes the last
/// occurrence.
pub(crate) fn with_one_shot(mut persisted: Vec<String>, one_shot: &[String]) -> Vec<String> {
    persisted.extend(one_shot.iter().cloned());
    persisted
}

/// The manifest and lock of a pixi project as they are now, `None` for one that
/// is absent, keyed by path so `restore_pixi_files` can put both back exactly.
pub(crate) fn snapshot_pixi_files(pixi_dir: &std::path::Path) -> Vec<(std::path::PathBuf, Option<Vec<u8>>)> {
    ["pixi.toml", "pixi.lock"]
        .iter()
        .map(|f| {
            let path = pixi_dir.join(f);
            let content = std::fs::read(&path).ok();
            (path, content)
        })
        .collect()
}

/// Put back what `snapshot_pixi_files` captured, absence included, each file
/// whatever became of the others; Err names those not restored.
pub(crate) fn restore_pixi_files(snapshot: &[(std::path::PathBuf, Option<Vec<u8>>)]) -> std::result::Result<(), String> {
    let failed: Vec<String> = snapshot
        .iter()
        .filter_map(|(path, content)| {
            let restored = match content {
                Some(bytes) => std::fs::write(path, bytes),
                None => std::fs::remove_file(path).or_else(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) }
                }),
            };
            restored.err().map(|e| format!("{} ({e})", path.display()))
        })
        .collect();
    if failed.is_empty() { Ok(()) } else { Err(failed.join(", ")) }
}

/// ENV-6: the error of a change whose rollback left `failed` (what it could
/// not restore, and why) unrestored: the change's own error, and the repair.
pub(crate) fn rollback_error(err: ManagerError, env: &str, failed: &[String]) -> ManagerError {
    if failed.is_empty() {
        return err;
    }
    ManagerError::EnvError(format!(
        "{err}\n  Undoing the change also failed, so '{env}' may be left half-changed; could not \
         restore: {}.\n  Set back with `mim modify --env {env}` any setting still the new one, then \
         repair it with `mim update --env {env} --reinit`, or remove it with `mim rm {env}`.",
        failed.join("; ")
    ))
}

/// ENV-6: mark `change` as rebuilding by `mim <command>`. After a rebuild
/// that did not finish, the success marker may describe a build that is no
/// longer there, so the rebuild runs whatever it says.
pub(crate) fn begin_rebuild(
    change: &mut crate::changing::Change,
    scope: Scope,
    name: &str,
    ec: &EnvironmentConfig,
    command: &str,
) -> Result<()> {
    change.rebuilding(command)?;
    if change.inherited() {
        clear_materialized_marker(scope, name, ec);
    }
    Ok(())
}

/// Delete the `materialized.toml` success marker so the next materialize is
/// forced to re-solve + rebuild instead of taking the unchanged-manifest skip.
/// Best-effort.
pub(crate) fn clear_materialized_marker(scope: Scope, name: &str, ec: &EnvironmentConfig) {
    if let Ok(marker) = materialized_marker(scope, name, ec.backend.is_native()) {
        let _ = std::fs::remove_file(marker);
    }
}

/// Discard everything an environment derived from its inputs, so the rebuild
/// that follows produces it all again from what persists: the settings
/// (`mim modify`), the installed programs and their dependencies, the pinned
/// languages, and the deposited module pins. What goes: the scratch builds, the
/// interpreter pins, the solve cache, the lock, the solved conda prefix, and
/// the success marker. The language bindings go with the rebuild's own
/// `morloc init -f`, which cleans what it owns before building.
///
/// Installed programs keep their launchers and manifests, which is what makes
/// them persistent; a compiled pool built against the previous runtime is
/// rebuilt by the next `morloc make`, as after any update.
pub(crate) fn reset_for_reinit(lock: &envstore::EnvLock, scope: Scope, name: &str, ec: &EnvironmentConfig) -> Result<()> {
    require_not_serving(scope, name, format!(
        "environment '{name}' is being served; stop it first with \
         'mim stop --env {name}', then rebuild it."
    ))?;
    let data_dir = cfg::env_data_dir(scope, name)?;
    discard_derived_state(lock, &data_dir, ec.backend.container_engine())?;
    clear_materialized_marker(scope, name, ec);
    eprintln!(
        "Discarded the solved toolchain, scratch builds and language bindings of \
         '{name}'; rebuilding it from its settings and installed programs..."
    );
    Ok(())
}

/// The filesystem half of `reset_for_reinit`, on an environment data dir: drop
/// the scratch specs, the interpreter pins, the solve cache, the lock, and the
/// solved prefix (the engine volume when `engine` manages one, and any prefix
/// tree or record mirror under the pixi project).
fn discard_derived_state(
    lock: &envstore::EnvLock,
    data_dir: &std::path::Path,
    engine: Option<ContainerEngine>,
) -> Result<()> {
    let ctx = envstore::EnvContext::new(data_dir);
    ctx.clear_scratch(lock)?;
    ctx.clear_abi_lock()?;
    ctx.clear_solve_cache()?;
    let pixi_dir = ctx.pixi_dir();
    let remove = |path: &std::path::Path, dir: bool| -> Result<()> {
        let result = if dir {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        };
        match result {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(ManagerError::EnvError(format!(
                "cannot remove {}: {e}",
                path.display()
            ))),
        }
    };
    remove(&pixi_dir.join("pixi.lock"), false)?;
    // The prefix: an engine volume for a container, a directory under the pixi
    // project for native (and for a container an empty mount point, or the tree
    // an older mim solved onto the host). The record mirror goes with it, so
    // nothing describes a world that no longer exists.
    if let Some(engine) = engine {
        let volume = paths::prefix_volume(data_dir);
        let present = match container::probe(engine, "volume", &volume) {
            container::Probe::Present => true,
            container::Probe::Absent => false,
            container::Probe::Unknown(why) => {
                return Err(ManagerError::EnvError(format!(
                    "cannot ask {} about the conda prefix volume '{volume}' ({why}); \
                     retry where the engine is reachable.",
                    engine.name()
                )))
            }
        };
        if present && !container::volume_remove(engine, &volume).success() {
            return Err(ManagerError::EnvError(format!(
                "cannot remove the conda prefix volume '{volume}'; is a container of \
                 this environment still running? Stop it and run this again."
            )));
        }
    }
    remove(&morloc_deps::abi::conda_prefix(&pixi_dir), true)?;
    remove(&pixi_dir.join(morloc_deps::abi::CONDA_META_MIRROR), true)?;
    ctx.clear_solving_mark(lock)?;
    Ok(())
}

/// What `update` is asked to do. With neither `latest` nor `morloc_version`
/// the environment keeps its version.
pub(crate) struct UpdateRequest {
    pub morloc_version: Option<String>,
    pub latest: bool,
    pub reinit: bool,
    pub ignore_module_compat: bool,
    pub engine_args: Vec<String>,
}

/// `update`: rebuild environment `name`, moving its morloc version as
/// `req` asks, after refusing a target an installed module cannot use.
pub(crate) fn update_environment(
    scope: Scope,
    name: &str,
    ec: &EnvironmentConfig,
    req: &UpdateRequest,
    verbose: bool,
) -> Result<()> {
    // A local-runtime env's version tracks its adopted binary; a bare update
    // re-adopts the rebuilt binary.
    if ec.is_local_runtime() && (req.latest || req.morloc_version.is_some()) {
        return Err(ManagerError::EnvError(format!(
            "environment '{name}' uses a local runtime (--local-runtime); its \
             morloc version tracks the adopted binary and cannot be moved to a \
             release. Rebuild morloc, then run `mim update --env \
             {name}` (no version) to re-adopt it."
        )));
    }
    // None is the newest release.
    let requested = match (&req.morloc_version, req.latest) {
        (_, true) => None,
        (Some(v), false) => Some(v.clone()),
        (None, false) => Some(provision::require_current_version(ec, name)?),
    };
    // The gate's resolved version is the one rebuilt, so the two cannot
    // disagree on a "latest" target.
    let requested = gate_module_compat(scope, name, &requested, req.ignore_module_compat)?.or(requested);
    let data_dir = cfg::env_data_dir(scope, name)?;
    // DEP-4
    let lock = crate::envlock::adopted_env_lock(&data_dir)?;
    // ENV-6: what refuses a rebuild refuses before the mark.
    refuse_rebuild_while_serving(scope, name)?;
    crate::cert::recorded_bundle(ec, &data_dir)?;
    let mut change = crate::changing::begin(scope, name)?;
    begin_rebuild(&mut change, scope, name, ec, if req.reinit { "update --reinit" } else { "update" })?;
    // --reinit rebuilds everything derived from the inputs; a one-shot build
    // flag asks for a build whatever the marker says of the last one.
    if req.reinit {
        reset_for_reinit(&lock, scope, name, ec)?;
    } else if !req.engine_args.is_empty() {
        clear_materialized_marker(scope, name, ec);
    }
    rematerialize_env(&lock, scope, name, &[], requested, &req.engine_args, verbose)?;
    change.rebuilt();
    Ok(())
}

/// Re-solve and re-materialize an environment from the union of every installed
/// program's envspec (`gather_env_specs`) plus any `extra_specs` not yet on disk
/// -- e.g. the dry envspec of a program about to be installed. Shared by
/// `update` (empty `extra_specs`) and `install`. The extra specs are EPHEMERAL:
/// they are never persisted; once the program builds, `morloc make --install`
/// writes its real `envspec.json`, which `gather_env_specs` then picks up. The
/// container/native solve caches make this a no-op when requirements are
/// unchanged. Every backend's rebuild then drops the in-env agent's record of
/// its last solve. `lock` comes from `adopted_env_lock`.
pub(crate) fn rematerialize_env(
    lock: &envstore::EnvLock,
    scope: Scope,
    name: &str,
    extra_specs: &[envspec::EnvSpec],
    requested_version: Option<String>,
    build_flags: &[String],
    verbose: bool,
) -> Result<()> {
    rematerialize_with(lock, scope, name, None, extra_specs, requested_version, build_flags, verbose)
}

/// Settings a change has not recorded yet, rebuilt from in place of the
/// recorded ones; the rebuild records the configuration when it succeeds.
pub(crate) struct Pending {
    pub ec: EnvironmentConfig,
    pub lang_pins: Vec<(String, Option<String>)>,
}

/// `rematerialize_env`, from `pending` settings when given.
#[allow(clippy::too_many_arguments)]
pub(crate) fn rematerialize_with(
    lock: &envstore::EnvLock,
    scope: Scope,
    name: &str,
    pending: Option<Pending>,
    extra_specs: &[envspec::EnvSpec],
    requested_version: Option<String>,
    build_flags: &[String],
    verbose: bool,
) -> Result<()> {
    // ENV-6: a prefix a build left part-installed is rebuilt whatever the
    // success marker says.
    let ctx = envstore::EnvContext::new(cfg::env_data_dir(scope, name)?);
    let part_installed = ctx.solving_marked(lock)? == Some(envstore::SolveMark::Interrupted);
    if part_installed {
        match &pending {
            Some(p) => clear_materialized_marker(scope, name, &p.ec),
            None => clear_materialized_marker(scope, name, &cfg::read_env_config(scope, name)?),
        }
    }
    // A failed rebuild may have rewritten part of the prefix, so the agent's
    // record of it goes either way; dropping it costs only a re-solve.
    let rebuilt = rematerialize_world(lock, scope, name, pending, extra_specs, requested_version, build_flags, verbose);
    forget_agent_solve(scope, name);
    rebuilt?;
    // A mark left behind only asks for another rebuild.
    if part_installed {
        let _ = ctx.clear_solving_mark(lock);
    }
    localdeps::sweep_store_or_warn(&ctx);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn rematerialize_world(
    lock: &envstore::EnvLock,
    scope: Scope,
    name: &str,
    pending: Option<Pending>,
    extra_specs: &[envspec::EnvSpec],
    requested_version: Option<String>,
    build_flags: &[String],
    verbose: bool,
) -> Result<()> {
    let (ec, lang_pins) = match pending {
        Some(p) => (p.ec, p.lang_pins),
        None => (cfg::read_env_config(scope, name)?, cfg::read_env_inputs(scope, name)?.lang_pins),
    };
    crate::cert::align(&ec, &cfg::env_data_dir(scope, name)?)?;
    let mut specs = gather_env_specs(lock, scope, name)?;
    specs.extend_from_slice(extra_specs);

    // The caller decides the version policy and passes the concrete tag to
    // provision (None => latest via resolve_release_tag). `update` passes the
    // recorded version to keep it, or an explicit target to move it; `install`
    // passes the recorded version.
    let effective_version = requested_version.as_deref();

    // Dev envs provision tooling for a source tree the developer builds from: a version change
    // re-points the stdlib base (re-solve lib deps) and re-provisions the tooling,
    // but builds NO compiler (that is the developer's, in the dev shell). Route to
    // the dev provisioner, updating the stdlib base.
    if let Some(dev) = ec.dev.clone() {
        let target = ec.container_target()?;
        let stdlib = resolve_stdlib_version(&provision::Trust::for_env(scope, name), effective_version)?;
        let source = std::path::PathBuf::from(&dev.source);
        let image_tag = build_dev_container_image(
            lock, scope, name, target, &specs, &source, &lang_pins, &ec.system_packages,
            &ec.conda_packages, &stdlib, &ec.base_image, build_flags,
        )?;
        // Re-stage the dependency agent so a newer platform-matched mim (or the
        // MORLOC_MIM_ENV override) propagates on update.
        stage_dev_agent(scope, name, target.arch)?;
        let mut ec = ec;
        // Preserve the prior recorded version if the new stdlib base fails to parse
        // (e.g. a malformed --morloc-version), so a bad input never silently wipes a
        // good version into None.
        let prev_version = ec.morloc_version.clone();
        ec.morloc_version = stdlib.parse::<Version>().ok().or(prev_version);
        ec.built_image = Some(image_tag);
        ec.rebuild_required = None;
        cfg::write_env_config(scope, name, &ec)?;
        eprintln!(
            "Note: dev env stdlib base is now {stdlib}. Rebuild the compiler from \
             source in the dev shell if `morloc make` fails after this stdlib change."
        );
        return Ok(());
    }

    // A local-runtime env re-adopts its developer-assembled dir LIVE on every
    // rematerialize (so a rebuilt binary is picked up), rather than provisioning
    // a release. `resolve_env_requirements` ignores `effective_version` when this
    // is set. Re-read from the persisted marker, never a version-keyed store, and
    // re-validate its shape (the borrowed dir may have been moved or cleaned since
    // creation) so a broken dir fails with the same precise error `new` gives.
    let local_runtime = match ec.local_runtime.as_ref() {
        Some(l) => Some(resolve_local_runtime(&l.source).map_err(ManagerError::EnvError)?),
        None => None,
    };

    if ec.backend.is_native() {
        // Persist the provisioned version so `ec.morloc_version` tracks what is
        // actually installed (symmetric with the container path below); without
        // this a native `update` leaves a stale version that misleads `doctor`
        // and the manifest-version check.
        let mver = materialize_native_env(lock, scope, name, &specs, &lang_pins, &ec.conda_packages, effective_version, local_runtime.as_deref(), verbose)?;
        let mut ec = ec;
        ec.morloc_version = mver.parse::<Version>().ok();
        ec.rebuild_required = None;
        cfg::write_env_config(scope, name, &ec)?;
        return Ok(());
    }

    let (image_tag, mver) = build_requirement_derived_image(
        lock, scope, name, ec.container_target()?, &specs, &lang_pins, &ec.system_packages,
        &ec.conda_packages, effective_version, local_runtime.as_deref(), &ec.base_image,
        build_flags,
    )?;
    let mut ec = ec;
    ec.built_image = Some(image_tag);
    ec.morloc_version = mver.parse::<Version>().ok();
    ec.rebuild_required = None;
    cfg::write_env_config(scope, name, &ec)?;
    Ok(())
}

/// Refuse a rebuild of environment `name` while it is served, or may be: the
/// rebuild writes the runtime and the prefix the server is running from.
/// Called where a backend has decided its requirements changed, so an
/// unchanged rebuild goes ahead.
pub(crate) fn refuse_rebuild_while_serving(scope: Scope, name: &str) -> Result<()> {
    crate::serve::state::require_not_serving(
        scope,
        name,
        format!(
            "Cannot rebuild environment '{name}' while it is being served: the \
             rebuild would overwrite the runtime it is running from. Run \
             'mim stop --env {name}' first."
        ),
    )
}

/// Drop the in-env agent's record of its last solve after the manager has
/// rebuilt the prefix: the manager's world differs from the agent's (it holds
/// back scratch builds' local deps), so a matching store digest would let the
/// agent's next sync fast-path onto a prefix missing what that program needs.
pub(crate) fn forget_agent_solve(scope: Scope, name: &str) {
    let cleared = cfg::env_data_dir(scope, name).and_then(|d| Ok(envstore::EnvContext::new(d).clear_solve_cache()?));
    if let Err(e) = cleared {
        eprintln!("Warning: could not reset the in-env solve cache for '{name}': {e}");
    }
}

/// Partition installed `(module, constraint)` pairs against a concrete target
/// compiler version into (violations, unparseable). A module violates when its
/// range excludes the target; an unparseable stored constraint is neither (the
/// caller warns and ignores it). Pure -- no IO -- so it is unit-testable.
fn classify_module_compat(
    constrained: &[(String, String)],
    target: &str,
) -> (Vec<(String, String)>, Vec<(String, String)>) {
    let mut violations = Vec::new();
    let mut unparseable = Vec::new();
    for (module, spec) in constrained {
        match constraint::VersionRange::parse(spec) {
            Ok(range) if !range.satisfies(target) => {
                violations.push((module.clone(), spec.clone()))
            }
            Ok(_) => {}
            Err(_) => unparseable.push((module.clone(), spec.clone())),
        }
    }
    (violations, unparseable)
}

/// Refuse an update when an installed module's declared `morloc-version`
/// excludes the target compiler. Reads constraints from the env's `.module`
/// manifests; makes no network call unless a constrained module exists. A
/// non-numeric target (dev build) or an unparseable stored constraint warns and
/// passes, mirroring the compiler-side gate. Returns the concrete target it
/// resolved (`Some`) so the caller reuses one version for the rebuild, or `None`
/// when there was nothing to check.
pub(crate) fn gate_module_compat(
    scope: Scope,
    name: &str,
    requested: &Option<String>,
    ignore: bool,
) -> Result<Option<String>> {
    let fdb = cfg::env_data_dir(scope, name)?.join("fdb");
    let constrained: Vec<(String, String)> = freeze::scan_modules(&fdb.to_string_lossy())?
        .into_iter()
        .filter_map(|m| m.morloc_version.map(|c| (m.name, c)))
        .collect();
    if constrained.is_empty() {
        return Ok(None);
    }

    let target = resolve_target_version(&provision::Trust::for_env(scope, name), requested)?;
    if !constraint::is_numeric_version(&target) {
        eprintln!(
            "Warning: target morloc version '{target}' is not a plain numeric \
             version; skipping the module-compatibility check."
        );
        return Ok(Some(target));
    }

    let (violations, unparseable) = classify_module_compat(&constrained, &target);
    for (module, spec) in &unparseable {
        eprintln!(
            "Warning: module '{module}' has an unparseable morloc-version \
             '{spec}'; skipping it in the compatibility check."
        );
    }
    if violations.is_empty() {
        return Ok(Some(target));
    }

    let mut msg = format!(
        "Cannot move environment '{name}' to morloc {target}: {} installed \
         module(s) require a different compiler:\n",
        violations.len()
    );
    for (module, spec) in &violations {
        msg.push_str(&format!("  - {module} requires morloc {spec}\n"));
    }
    if ignore {
        eprintln!("{msg}Proceeding anyway (--ignore-module-compat).");
        Ok(Some(target))
    } else {
        msg.push_str(
            "Install compatible versions of these modules, or re-run with \
             --ignore-module-compat to override.",
        );
        Err(ManagerError::EnvError(msg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::types::Phase;
    use crate::types::FlagConfig;
    use crate::envlock::env_lock;

    #[test]
    fn a_prefix_left_on_the_host_is_reported_as_an_older_layout() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("k");
        // What an environment provisioned before the prefix moved looks like:
        // a solved prefix on the host, and no record mirror beside the manifest.
        let prefix = morloc_deps::abi::conda_prefix(&root.join("pixi")).join("conda-meta");
        std::fs::create_dir_all(&prefix).unwrap();
        std::fs::write(prefix.join("python-3.13.1-h1234.json"), "{}").unwrap();
        std::fs::create_dir_all(root.join("runtime").join("bin")).unwrap();

        let err = require_materialized(&root.to_string_lossy(), false).unwrap_err().to_string();
        assert!(err.contains("provisioned by an older mim"), "{err}");
        assert!(err.contains("mim update --env k"), "{err}");
        assert!(err.contains(&prefix.parent().unwrap().display().to_string()), "{err}");
        // The generic wording sends the user hunting for an install that failed.
        assert!(!err.contains("not materialized"), "{err}");
    }

    #[test]
    fn an_environment_that_was_never_provisioned_still_reports_that() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("k");
        std::fs::create_dir_all(root.join("pixi")).unwrap();
        std::fs::create_dir_all(root.join("runtime").join("bin")).unwrap();

        let err = require_materialized(&root.to_string_lossy(), false).unwrap_err().to_string();
        assert!(err.contains("not materialized"), "{err}");
        assert!(!err.contains("older mim"), "{err}");
    }

    #[test]
    fn module_compat_classification() {
        let mods = vec![
            ("stdlib".to_string(), ">=0.98, <0.99".to_string()),
            ("loose-a".to_string(), ">=0.99".to_string()),
            ("loose-b".to_string(), "*".to_string()),
            ("weird".to_string(), "not-a-version".to_string()),
        ];
        // Target 0.98.2: stdlib ok, loose-a violates (needs >=0.99), * ok,
        // weird is unparseable (warned+ignored, never a violation).
        let (viol, unparseable) = classify_module_compat(&mods, "0.98.2");
        let vnames: Vec<&str> = viol.iter().map(|(m, _)| m.as_str()).collect();
        let unames: Vec<&str> = unparseable.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(vnames, vec!["loose-a"]);
        assert_eq!(unames, vec!["weird"]);

        // Target 0.99.0: stdlib now violates (excluded by <0.99), loose-a ok.
        let (viol, _) = classify_module_compat(&mods, "0.99.0");
        let vnames: Vec<&str> = viol.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(vnames, vec!["stdlib"]);
    }

    #[test]
    fn discard_derived_state_keeps_what_persists() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path();
        let ctx = envstore::EnvContext::new(data_dir);
        let spec = r#"{"envspec_version":2,"morloc_version":"0.99.0","languages":[{"lang":"py"}]}"#;
        ctx.write_spec(&env_lock(ctx.env_home()).unwrap(), "keeper", envstore::Provenance::Installed, spec).unwrap();
        ctx.write_spec(&env_lock(ctx.env_home()).unwrap(), "scratchy", envstore::Provenance::Scratch, spec).unwrap();
        ctx.write_conda_extras(&["bat".to_string()]).unwrap();
        let pixi = ctx.pixi_dir();
        std::fs::create_dir_all(morloc_deps::abi::conda_prefix(&pixi).join("conda-meta")).unwrap();
        std::fs::create_dir_all(pixi.join(morloc_deps::abi::CONDA_META_MIRROR)).unwrap();
        std::fs::write(pixi.join("pixi.toml"), "").unwrap();
        std::fs::write(pixi.join("pixi.lock"), "").unwrap();
        std::fs::write(pixi.join(".morloc-activation.json"), "[]").unwrap();
        std::fs::write(pixi.join(".morloc-solved-digest"), "x").unwrap();
        std::fs::write(ctx.requirements_dir().join("abi-lock.json"), spec).unwrap();
        // The runtime and installed launchers are not this step's to touch.
        std::fs::create_dir_all(data_dir.join("exe/keeper")).unwrap();

        discard_derived_state(&env_lock(data_dir).unwrap(), data_dir, None).unwrap();

        assert_eq!(ctx.installed_program_names().unwrap(), vec!["keeper".to_string()]);
        assert_eq!(ctx.program_names().unwrap(), vec!["keeper".to_string()]);
        assert_eq!(ctx.read_conda_extras().unwrap(), vec!["bat".to_string()]);
        assert!(!ctx.has_abi_lock());
        assert!(!pixi.join("pixi.lock").exists());
        assert!(!pixi.join(".morloc-activation.json").exists());
        assert!(!pixi.join(".morloc-solved-digest").exists());
        assert!(!morloc_deps::abi::conda_prefix(&pixi).exists());
        assert!(!pixi.join(morloc_deps::abi::CONDA_META_MIRROR).exists());
        // The manifest is re-rendered by the rebuild; leaving it is harmless.
        assert!(data_dir.join("exe/keeper").is_dir());
        // Idempotent: a second discard on the emptied env is not an error.
        discard_derived_state(&env_lock(data_dir).unwrap(), data_dir, None).unwrap();
    }

    #[test]
    fn build_phase_flags_put_the_one_shot_flags_after_the_persisted_ones() {
        let yaml = "build:\n  all:\n    - --pull\n";
        let fc: FlagConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(
            with_one_shot(fc.materialize(Phase::Build, ContainerEngine::Docker), &["--no-cache".to_string()]),
            vec!["--pull", "--no-cache"]
        );
        assert_eq!(
            with_one_shot(FlagConfig::default().materialize(Phase::Build, ContainerEngine::Docker), &[]),
            Vec::<String>::new()
        );
    }
    /// A rebuild is refused while the environment is served, and while its
    /// engine cannot say whether it is; with no server it goes ahead.
    #[test]
    fn a_rebuild_is_refused_while_the_environment_is_served() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        assert!(refuse_rebuild_while_serving(Scope::Local, "e").is_ok());
        let rt = crate::types::ServeRuntime {
            mcp: Vec::new(),
            api: Vec::new(),
            eval: false,
            host: "127.0.0.1".to_string(),
            port: 8080,
            token_required: false,
            handle: crate::types::ServeHandle::Container {
                name: "morloc-serve-u-e".to_string(),
                launch: "L".to_string(),
                store: crate::container::current_store(ContainerEngine::Docker).unwrap(),
            },
        };
        cfg::write_serve_runtime(Scope::Local, "e", &rt).unwrap();
        {
            let _answer = crate::container::test_engine::answer_inspect(Ok("id\t/morloc-serve-u-e\ttrue\tL\te\tlocal"));
            let err = refuse_rebuild_while_serving(Scope::Local, "e").unwrap_err();
            assert!(err.to_string().contains("while it is being served"), "{err}");
        }
        let _engine = crate::container::test_engine::use_program(crate::container::test_engine::UNANSWERING);
        let err = refuse_rebuild_while_serving(Scope::Local, "e").unwrap_err();
        assert!(err.to_string().contains("cannot tell"), "{err}");
    }


    /// `update` refuses, before building anything, to move a local-runtime
    /// env to a release, and to keep a version an env does not record.
    #[test]
    fn update_refuses_a_version_it_cannot_target() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        let req = |latest, version: Option<&str>| UpdateRequest {
            morloc_version: version.map(str::to_string),
            latest,
            reinit: false,
            ignore_module_compat: false,
            engine_args: Vec::new(),
        };
        let mut ec = EnvironmentConfig::new_backend(
            "e".to_string(), crate::types::Backend::Native, String::new(), None, None, Vec::new(), Vec::new(),
        );
        let err = update_environment(Scope::Local, "e", &ec, &req(false, None), false).unwrap_err();
        assert!(err.to_string().contains("has no usable morloc version"), "{err}");
        ec.local_runtime = Some(crate::types::LocalRuntimeConfig { source: "/nonexistent".to_string() });
        for r in [req(true, None), req(false, Some("0.98.1"))] {
            let err = update_environment(Scope::Local, "e", &ec, &r, false).unwrap_err();
            assert!(err.to_string().contains("uses a local runtime"), "{err}");
        }
    }

    /// ENV-6: a rollback that fails says so, and names what it could not
    /// restore and the repair; one that succeeds reports only the change's
    /// own error.
    #[test]
    fn a_failed_rollback_is_reported_with_its_repair() {
        let err = || ManagerError::EnvError("the build failed".to_string());
        assert_eq!(rollback_error(err(), "e", &[]).to_string(), err().to_string());
        let msg = rollback_error(err(), "e", &["its inputs (denied)".to_string()]).to_string();
        assert!(msg.contains("the build failed") && msg.contains("its inputs (denied)"), "{msg}");
        assert!(msg.contains("mim modify --env e") && msg.contains("mim update --env e --reinit"), "{msg}");
        let dir = tempfile::tempdir().unwrap();
        let missing_dir = dir.path().join("gone/pixi.toml");
        let err = restore_pixi_files(&[(missing_dir.clone(), Some(b"x".to_vec()))]).unwrap_err();
        assert!(err.contains("gone/pixi.toml"), "{err}");
        assert!(restore_pixi_files(&[(dir.path().join("absent"), None)]).is_ok());
    }
}
