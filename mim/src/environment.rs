use std::fs;
use std::path::Path;

use serde::Serialize;

use crate::config;
use crate::container::{self, image_exists_locally, Probe};
use crate::error::{ManagerError, Result};
use crate::serve;
use crate::types::*;
use crate::paths;
use crate::provision::is_latest_spec;
use crate::provision::strip_v_prefix;
use std::collections::HashSet;

use crate::config as cfg;
use crate::environment;

// ======================================================================
// Public types
// ======================================================================


/// The environments `mim ls` lists: each scope asked for, with the remnants
/// a failed `new` left in it (ENV-2).
pub struct ListReport {
    pub local: Vec<EnvInfo>,
    pub system: Vec<EnvInfo>,
    pub local_remnants: Vec<(String, crate::creating::Remnant)>,
    pub system_remnants: Vec<(String, crate::creating::Remnant)>,
}

/// The environments of the local and system scopes, each only if asked for.
pub fn list_report(local: bool, system: bool) -> ListReport {
    let envs = |show: bool, scope: Scope| {
        if show { list_environments(scope, default_in(scope).as_deref()) } else { Vec::new() }
    };
    let remnants = |show: bool, scope: Scope| if show { crate::creating::list_remnants(scope) } else { Vec::new() };
    ListReport {
        local: envs(local, Scope::Local),
        system: envs(system, Scope::System),
        local_remnants: remnants(local, Scope::Local),
        system_remnants: remnants(system, Scope::System),
    }
}

/// Info returned by list_environments.
#[derive(Serialize)]
pub struct EnvInfo {
    pub name: String,
    pub morloc_version: Option<Version>,
    pub is_default: bool,
    /// A dev environment (built from a source tree). For these the
    /// version above is the stdlib base, not the compiler.
    pub is_dev: bool,
    /// The image architecture of a docker/podman env; `None` for the other
    /// backends, which build for and run on the host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arch: Option<crate::arch::Arch>,
}

// ======================================================================
// Image resolution
// ======================================================================










/// Detect the morloc version by running `morloc --version` inside the image.
/// For docker/podman this uses `<engine> run --rm <ref>`; for apptainer it
/// uses `apptainer exec <sif-path>`.
pub fn detect_morloc_version(engine: ContainerEngine, image: &str) -> Result<Version> {
    let cfg = container::RunConfig {
        command: Some(vec!["morloc".to_string(), "--version".to_string()]),
        ..container::RunConfig::new(image)
    };
    let (status, stdout, stderr) = container::container_run_quiet(engine, &cfg)?;
    if !status.success() {
        return Err(ManagerError::EnvError(format!(
            "Image '{image}' does not have a working morloc binary: {}",
            stderr.trim()
        )));
    }

    let ver_out = stdout.trim().to_string();
    Version::from_command_output(&ver_out).ok_or_else(|| {
        ManagerError::EnvError(format!(
            "Could not parse morloc version from image '{image}' output: {ver_out}"
        ))
    })
}


// ======================================================================
// Core operations
// ======================================================================

/// Longest environment name. It is a path component, part of a container
/// name and the bulk of an image tag, whose limit is 128 characters.
pub const MAX_ENV_NAME_LEN: usize = 64;

/// Validate an environment name: ASCII letters, digits, `-`, `_` and `.`,
/// starting with a letter or digit. Every derived engine name (image tag,
/// container name, volume) and path then holds it without escaping.
pub fn validate_env_name(name: &str) -> Result<()> {
    let ok = name.len() <= MAX_ENV_NAME_LEN
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    if !ok {
        return Err(ManagerError::EnvError(format!(
            "Invalid environment name '{name}': use ASCII letters, digits, '-', '_' and '.', \
             starting with a letter or digit, at most {MAX_ENV_NAME_LEN} characters"
        )));
    }
    Ok(())
}

/// PROV-11: refuse to launch an environment that must be rebuilt first.
pub fn require_built(name: &str, ec: &EnvironmentConfig) -> Result<()> {
    match &ec.rebuild_required {
        None => Ok(()),
        Some(why) => Err(ManagerError::EnvError(format!(
            "environment '{name}' {why}; rebuild it with `mim update --env {name}`"
        ))),
    }
}

/// An environment name as an image repository component, which must be
/// lowercase with single separators between alphanumeric runs. A name that
/// needs changing gets a short hash of the original, so `Foo` and `foo` stay
/// apart.
pub fn image_repo_component(name: &str) -> String {
    let mut out = String::new();
    let mut sep = String::new();
    for c in name.to_ascii_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            if !out.is_empty() && !sep.is_empty() {
                let legal = sep.chars().all(|c| c == '-') || matches!(sep.as_str(), "." | "_" | "__");
                out.push_str(if legal { &sep } else { "-" });
            }
            sep.clear();
            out.push(c);
        } else {
            sep.push(c);
        }
    }
    if out == name {
        return out;
    }
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(name.as_bytes());
    let hash = crate::provision::hex_lower(&digest[..3]);
    if out.is_empty() { hash } else { format!("{out}-{hash}") }
}




/// The lock of an environment whose store exists; one with none has no build
/// to wait for.
fn lock_if_present(data_dir: &std::path::Path) -> Result<Option<morloc_deps::envstore::EnvLock>> {
    if !data_dir.is_dir() {
        return Ok(None);
    }
    Ok(Some(morloc_deps::envstore::EnvContext::new(data_dir).lock_env_as_is()?))
}

/// Remove an environment and all its data (ENV-7). `engine` is the container
/// engine for container-backed environments, or `None` for native ones. The
/// server is stopped and the engine's objects (image, prefix volume) are
/// confirmed gone before any file is deleted; the configuration record goes
/// last. Any step that fails stops the removal and keeps the record, so `rm`
/// can be retried.
pub fn remove_environment(engine: Option<ContainerEngine>, scope: Scope, name: &str) -> Result<()> {
    let ec = config::read_env_config(scope, name)
        .map_err(|_| ManagerError::EnvironmentNotFound(name.to_string()))?;
    // DEP-4
    let _lock = lock_if_present(&config::env_data_dir(scope, name))?;

    // SERVE-3: only the container the record names, in the store it names.
    match config::read_serve_runtime(scope, name)?.map(|rt| rt.handle) {
        Some(ServeHandle::Native { pid, pgid, start, boot }) => {
            if let crate::serve::leader::NativeStop::Stale(why) = crate::serve::leader::stop_native_serve(pid, pgid, start, boot.as_deref())? {
                eprintln!("'{name}' was not serving: {why}.");
            }
        }
        Some(ServeHandle::Container { name: recorded, launch, store }) => match serve::state::served(&store, &recorded, &launch) {
            serve::state::Served::Unknown(why) => {
                return Err(ManagerError::EnvError(format!(
                    "cannot tell whether '{name}' is serving: {why}. Nothing was removed."
                )))
            }
            serve::state::Served::Gone => {}
            _ => serve::stop_serve_container(&store, &recorded, &launch, false)?,
        },
        None => {}
    }

    if let (Some(ContainerEngine::Docker), Some(img)) = (engine, ec.built_image.as_deref()) {
        // Without the image there is nothing to reclaim with; any foreign file
        // then makes `remove_tree` name the directory to clear by hand.
        if container::image_exists_locally(ContainerEngine::Docker, img) {
            container::reclaim_if_foreign(img, &config::env_data_dir(scope, name))?;
        }
    }

    if let Some(engine) = engine {
        if let Some(ref img) = ec.built_image {
            remove_engine_object(engine, "image", img, || {
                container::remove_image(engine, img);
            })?;
        }
        // The solved conda prefix lives in an engine volume rather than under the
        // env data dir.
        let volume = paths::prefix_volume(&config::env_data_dir(scope, name));
        remove_engine_object(engine, "volume", &volume, || {
            let _ = container::volume_remove(engine, &volume);
        })?;
    }

    remove_tree(&config::env_data_dir(scope, name), name)?;
    remove_tree(&config::env_config_dir(scope, name), name)?;

    clear_defaults_naming(name);

    Ok(())
}

/// Remove an engine object with `remove` if the engine reports it, and fail
/// unless the engine then reports it absent. An engine that cannot answer is
/// a failure, never taken for absence.
pub(crate) fn remove_engine_object(
    engine: ContainerEngine,
    kind: &str,
    object: &str,
    remove: impl FnOnce(),
) -> Result<()> {
    let unknown = |why: String| {
        ManagerError::EnvError(format!(
            "cannot ask {} whether {kind} {object} exists ({why}); nothing more was \
             removed. Retry where the engine is reachable.",
            engine.name()
        ))
    };
    match container::probe(engine, kind, object) {
        Probe::Absent => return Ok(()),
        Probe::Unknown(why) => return Err(unknown(why)),
        Probe::Present => remove(),
    }
    match container::probe(engine, kind, object) {
        Probe::Absent => Ok(()),
        Probe::Unknown(why) => Err(unknown(why)),
        Probe::Present => Err(ManagerError::EnvError(format!(
            "could not remove {kind} {object} (is something still using it?); \
             nothing more was removed. Free it and retry."
        ))),
    }
}

/// Delete a directory tree. A tree with read-only directories of the
/// caller's own (a Go module cache, say) is made writable and retried.
pub(crate) fn remove_tree(path: &Path, env: &str) -> Result<()> {
    if fs::symlink_metadata(path).is_err() {
        return Ok(());
    }
    if fs::remove_dir_all(path).is_ok() {
        return Ok(());
    }
    make_dirs_writable(path);
    fs::remove_dir_all(path).map_err(|e| {
        ManagerError::EnvError(format!(
            "could not remove {} ({e}); some files there are not yours to delete. \
             Remove the directory by hand, then run `mim rm {env}` again.",
            path.display()
        ))
    })
}

fn make_dirs_writable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = fs::symlink_metadata(path) else { return };
    if !meta.is_dir() {
        return;
    }
    let mode = meta.permissions().mode();
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700));
    if let Ok(entries) = fs::read_dir(path) {
        for e in entries.flatten() {
            make_dirs_writable(&e.path());
        }
    }
}

/// ENV-5: clear every default that named the just-removed environment
/// `name`. Defaults are bare names resolved local-first, so a default still
/// names an environment while one of that name survives in either scope.
fn clear_defaults_naming(name: &str) {
    if config::find_env_scope(name).is_ok() {
        return;
    }
    for cfg_scope in [Scope::Local, Scope::System] {
        let cfg_path = config::config_path(cfg_scope);
        if let Ok(cfg) = config::read_config::<Config>(&cfg_path) {
            if cfg.default_env.as_deref() == Some(name) {
                let new_cfg = Config { default_env: None, ..cfg };
                let _ = config::write_config(&cfg_path, &new_cfg);
            }
        }
    }
}

/// The tag of the requirement-derived image an environment builds for itself.
/// Derived from the name, so a rename re-tags it, and qualified by scope and,
/// for a personal environment, by uid: an engine store can be shared (docker
/// has one per host), and environments of the same name in different scopes
/// or of different users must not overwrite or delete each other's image.
pub fn env_image_tag(scope: Scope, name: &str) -> String {
    match scope {
        Scope::System => format!("localhost/morloc-env:system-{name}"),
        Scope::Local => format!("localhost/morloc-env:u{}-{name}", nix::unistd::getuid()),
    }
}

/// Why an environment cannot be renamed right now, checked before any side
/// effect. A native environment is refused outright: its conda prefix, its
/// MORLOC_HOME and every installed program's launcher and manifest carry the
/// absolute host path that includes the name, and none of them can be moved in
/// place.
pub fn validate_rename(scope: Scope, old: &str, new: &str, ec: &EnvironmentConfig) -> Result<()> {
    validate_env_name(new)?;
    if new == old {
        return Err(ManagerError::EnvError(format!(
            "environment '{old}' already has that name; nothing to rename."
        )));
    }
    if config::env_config_dir(scope, new).exists() || config::env_data_dir(scope, new).exists() {
        return Err(ManagerError::EnvError(format!(
            "an environment named '{new}' already exists; pick another name, or remove \
             it first with 'mim rm {new}'."
        )));
    }
    if ec.backend.is_native() {
        return Err(ManagerError::EnvError(format!(
            "environment '{old}' uses the native backend, whose toolchain, runtime and \
             installed programs are built at absolute paths that include its name; it \
             cannot be renamed in place. Create the environment again under the new \
             name with 'mim new {new} --engine none' and reinstall its programs."
        )));
    }
    Ok(())
}

/// Rename a container-backed environment: its config and data directories move,
/// its record is rewritten under the new name, and every engine-side object
/// derived from the name follows -- the built image is re-tagged and the solved
/// conda prefix is copied into the volume named for the new data directory,
/// since neither docker nor podman can rename a volume. Paths inside the
/// container are the same for every environment, so nothing in the moved trees
/// needs rewriting. A default that pointed at the old name follows it.
///
/// Every step that can fail is undone in reverse if a later one does, so a
/// failed rename leaves the environment exactly as it was. The caller has
/// already checked that nothing is serving it.
pub fn rename_environment(
    scope: Scope,
    old: &str,
    new: &str,
    ec: &EnvironmentConfig,
) -> Result<EnvironmentConfig> {
    validate_rename(scope, old, new, ec)?;
    let old_data = config::env_data_dir(scope, old);
    // DEP-4
    let _lock = lock_if_present(&old_data)?;
    let new_data = config::env_data_dir(scope, new);
    let old_cfg = config::env_config_dir(scope, old);
    let new_cfg = config::env_config_dir(scope, new);
    let engine = ec.backend.container_engine().filter(|e| e.is_oci());
    let mut new_ec = ec.clone();
    new_ec.name = new.to_string();

    // Each completed step pushes its reversal; a failure runs them last-first.
    let mut undo: Vec<Box<dyn FnOnce()>> = Vec::new();
    let fail = |undo: Vec<Box<dyn FnOnce()>>, e: ManagerError| -> Result<EnvironmentConfig> {
        for step in undo.into_iter().rev() {
            step();
        }
        Err(e)
    };

    // The solved prefix, keyed on the data directory path (see
    // `paths::prefix_volume`). Copied first: it is the slow step and the one
    // most likely to fail, and until the directories move nothing else has
    // changed.
    let mut old_volume: Option<String> = None;
    let mut old_tag: Option<String> = None;
    if let Some(engine) = engine {
        let from = paths::prefix_volume(&old_data);
        let has_volume = match container::probe(engine, "volume", &from) {
            Probe::Present => true,
            Probe::Absent => false,
            Probe::Unknown(why) => {
                return Err(ManagerError::EnvError(format!(
                    "cannot ask {} about the conda prefix volume '{from}' ({why}); \
                     nothing was renamed. Retry where the engine is reachable.",
                    engine.name()
                )))
            }
        };
        if has_volume {
            let Some(image) = ec
                .built_image
                .as_deref()
                .filter(|img| image_exists_locally(engine, img))
            else {
                return Err(ManagerError::EnvError(format!(
                    "environment '{old}' has a solved conda prefix but no built image to \
                     copy it with; rebuild first with 'mim update --env {old}'."
                )));
            };
            let to = paths::prefix_volume(&new_data);
            eprintln!("Copying the solved conda prefix of '{old}' to its new volume...");
            let mount = format!("{}/.pixi", paths::CONTAINER_PIXI_DIR);
            let platform = ec.oci_arch()?;
            if let Err(msg) = container::volume_copy(engine, image, platform, &from, &to, &mount) {
                let _ = container::volume_remove(engine, &to);
                return Err(ManagerError::EnvError(format!(
                    "could not copy the conda prefix volume of '{old}':\n{msg}"
                )));
            }
            let to_undo = to.clone();
            undo.push(Box::new(move || {
                let _ = container::volume_remove(engine, &to_undo);
            }));
            old_volume = Some(from);
        }
        // Only the name-derived tag follows the name; a custom tag stays valid.
        if ec.built_image.as_deref() == Some(env_image_tag(scope, old).as_str()) {
            let from = env_image_tag(scope, old);
            let to = env_image_tag(scope, new);
            if image_exists_locally(engine, &from) {
                if let Err(msg) = container::tag_image(engine, &from, &to) {
                    return fail(
                        undo,
                        ManagerError::EnvError(format!(
                            "could not re-tag the image of '{old}' as {to}:\n{msg}"
                        )),
                    );
                }
                let to_undo = to.clone();
                undo.push(Box::new(move || {
                    container::remove_image(engine, &to_undo);
                }));
                old_tag = Some(from);
            }
            new_ec.built_image = Some(to);
        }
    }

    // The directories. Each rename is within one parent, so it never crosses
    // a filesystem.
    if let Err(e) = fs::rename(&old_cfg, &new_cfg) {
        return fail(
            undo,
            ManagerError::EnvError(format!(
                "cannot move {} to {}: {e}",
                old_cfg.display(),
                new_cfg.display()
            )),
        );
    }
    {
        let (from, to) = (new_cfg.clone(), old_cfg.clone());
        undo.push(Box::new(move || {
            let _ = fs::rename(&from, &to);
        }));
    }
    if old_data.is_dir() {
        if let Err(e) = fs::rename(&old_data, &new_data) {
            return fail(
                undo,
                ManagerError::EnvError(format!(
                    "cannot move {} to {}: {e}",
                    old_data.display(),
                    new_data.display()
                )),
            );
        }
        let (from, to) = (new_data.clone(), old_data.clone());
        undo.push(Box::new(move || {
            let _ = fs::rename(&from, &to);
        }));
    }

    // A recorded host path (an apptainer image, a mounted home, a CA bundle)
    // that sat inside the trees that just moved has moved with them.
    let mut recorded: Vec<&mut String> = Vec::new();
    recorded.extend(new_ec.base_sif.as_mut());
    recorded.extend(new_ec.layered_sif.as_mut());
    recorded.extend(new_ec.mount_home.as_mut());
    recorded.extend(new_ec.cert_bundle.as_mut());
    recorded.extend(new_ec.dev.as_mut().map(|d| &mut d.source));
    recorded.extend(new_ec.local_runtime.as_mut().map(|l| &mut l.source));
    for p in recorded {
        let moved = relocate_path(p, &old_cfg, &new_cfg)
            .or_else(|| relocate_path(p, &old_data, &new_data));
        if let Some(m) = moved {
            *p = m;
        }
    }
    if let Err(e) = config::write_env_config(scope, new, &new_ec) {
        return fail(undo, e);
    }

    // Committed. What remains is cleanup of the old identity and the pointers
    // to it; none of it can un-rename the environment, so failures here are
    // reported, not unwound.
    // The serve record moved with the config dir and names a container that
    // no longer exists (the caller refused a live serve).
    config::remove_serve_runtime(scope, new);
    if let Some(engine) = engine {
        if let Some(v) = old_volume {
            if !container::volume_remove(engine, &v).success() {
                eprintln!("Warning: could not remove the old conda prefix volume {v}.");
            }
        }
        if let Some(t) = old_tag {
            if !container::remove_image(engine, &t) {
                eprintln!("Warning: could not drop the old image tag {t}.");
            }
        }
    }
    rename_default_pointers(scope, old, new);
    Ok(new_ec)
}

/// `path` with the `old_root` prefix replaced by `new_root`, or `None` when
/// the path does not lie under `old_root`.
fn relocate_path(path: &str, old_root: &std::path::Path, new_root: &std::path::Path) -> Option<String> {
    std::path::Path::new(path)
        .strip_prefix(old_root)
        .ok()
        .map(|rest| new_root.join(rest).to_string_lossy().into_owned())
}

/// Whether the default recorded in the `cfg_scope` config named the environment
/// that was just renamed (in `env_scope`), and so should now name it by its new
/// name. A local pointer resolves local-first, so it named this environment when
/// the environment was local, or when it was system-scope and no local
/// environment of the old name shadows it (`old_resolves` is false). A system
/// pointer only ever names a system environment.
fn default_pointer_follows(cfg_scope: Scope, env_scope: Scope, old_resolves: bool) -> bool {
    match cfg_scope {
        Scope::Local => env_scope == Scope::Local || !old_resolves,
        Scope::System => env_scope == Scope::System,
    }
}

/// Repoint every default that named the renamed environment. Best-effort: a
/// config that cannot be rewritten is reported, since the environment has
/// already moved.
fn rename_default_pointers(env_scope: Scope, old: &str, new: &str) {
    let old_resolves = config::find_env_scope(old).is_ok();
    for cfg_scope in [Scope::Local, Scope::System] {
        if !default_pointer_follows(cfg_scope, env_scope, old_resolves) {
            continue;
        }
        let cfg_path = config::config_path(cfg_scope);
        let Ok(cfg) = config::read_config::<Config>(&cfg_path) else { continue };
        if cfg.default_env.as_deref() != Some(old) {
            continue;
        }
        let new_cfg = Config {
            default_env: Some(new.to_string()),
            ..cfg
        };
        if config::write_config(&cfg_path, &new_cfg).is_err() {
            eprintln!(
                "Warning: could not update the default in {}; it still names '{old}'. \
                 Set it again with: mim modify --env {new} --set-default",
                cfg_path.display()
            );
        }
    }
}

/// List environments in the given scope.
pub fn list_environments(scope: Scope, default_env: Option<&str>) -> Vec<EnvInfo> {
    let names = config::list_env_names(scope);
    let mut result = Vec::new();
    for name in names {
        if let Ok(ec) = config::read_env_config(scope, &name) {
            result.push(EnvInfo {
                name: name.clone(),
                is_dev: ec.is_dev(),
                arch: ec.oci_arch().ok().flatten(),
                morloc_version: ec.morloc_version,
                is_default: default_env == Some(name.as_str()),
            });
        }
    }
    result
}

/// Tag an environment as the default by writing default_env to the given
/// write_scope config.
pub fn set_default_environment(name: &str, write_scope: Scope) -> Result<()> {
    // Verify the environment exists somewhere
    config::find_env_scope(name)?;

    let cfg = config::read_scope_config(write_scope)?;
    config::write_config(&config::config_path(write_scope), &Config { default_env: Some(name.to_string()), ..cfg })
}

/// Clear the default environment recorded in `write_scope`'s config, leaving
/// every other setting in that config alone.
///
/// Clearing the LOCAL default does not necessarily leave the machine with no
/// default: `resolve_default_env_name` falls through to the system config, so a
/// machine-wide default (if one is set) becomes the effective answer again.
/// Callers report which of the two happened via [`effective_default_env_name`].
pub fn clear_default_environment(write_scope: Scope) -> Result<()> {
    let cfg = config::read_scope_config(write_scope)?;
    config::write_config(&config::config_path(write_scope), &Config { default_env: None, ..cfg })
}

/// The default environment name that commands would resolve right now, or
/// `None` when there is none. Unlike `resolve_default_environment` this reads
/// only the name and never errors, so it can report the state after a change.
pub fn effective_default_env_name() -> Option<String> {
    resolve_default_env_name().ok()
}

/// Resolve the default environment. Checks local config first, then system.
/// Returns (name, scope where env config lives, EnvironmentConfig).
pub fn resolve_default_environment() -> Result<(String, Scope, EnvironmentConfig)> {
    // Find default_env name from config (local first, then system)
    let name = resolve_default_env_name()?;

    // Find which scope has the environment config
    let scope = config::find_env_scope(&name)?;
    let ec = config::read_env_config(scope, &name)?;
    Ok((name, scope, ec))
}

/// The environment commands use when given no `--env`, and its scope: the
/// personal default if it names an environment, else the machine-wide one.
/// A name present in both scopes resolves to the personal environment, and a
/// name naming nothing is skipped. Every display of "the default" reads this,
/// so it shows what commands will use.
pub fn effective_default() -> Option<(String, Scope)> {
    [Scope::Local, Scope::System].into_iter().find_map(|cfg_scope| {
        let name = config::read_config::<Config>(&config::config_path(cfg_scope))
            .ok()?
            .default_env?;
        let scope = config::find_env_scope(&name).ok()?;
        Some((name, scope))
    })
}

/// The effective default's name when it lives in `scope`.
pub fn default_in(scope: Scope) -> Option<String> {
    effective_default().filter(|(_, s)| *s == scope).map(|(n, _)| n)
}

fn resolve_default_env_name() -> Result<String> {
    if let Some((name, _)) = effective_default() {
        return Ok(name);
    }
    // Check if any environments exist to give a better suggestion
    let local_envs = config::list_env_names(Scope::Local);
    let system_envs = config::list_env_names(Scope::System);
    if local_envs.is_empty() && system_envs.is_empty() {
        Err(ManagerError::NoDefaultEnvironment)
    } else {
        // Label each entry with its scope so same-named envs are distinguishable.
        let mut available: Vec<String> = local_envs
            .iter()
            .map(|n| format!("{n} (local)"))
            .collect();
        available.extend(system_envs.iter().map(|n| format!("{n} (system)")));
        Err(ManagerError::EnvError(format!(
            "No default environment set. Pass --env <name>, or set a default with: \
             mim modify --env <name> --set-default\n\
             Available: {}",
            available.join(", ")
        )))
    }
}

// ======================================================================
// Internal
// ======================================================================

/// The programs installed in an environment, by name, read from the program
/// database. Directory names only: this notices what a build added, and says
/// nothing about whether what it added is sound.
pub(crate) fn installed_program_names(data_dir: &std::path::Path) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::new();
    if let Ok(entries) = std::fs::read_dir(data_dir.join("exe")) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                names.insert(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    names
}

/// The environment name to use when none is given, derived from the requested
/// morloc version: "latest" when tracking the latest release, else "v<version>"
/// (e.g. --morloc-version 0.90.0 -> "v0.90.0"). The name reflects the REQUESTED
/// spec, which is always known before provisioning; `ls`/`info` show the
/// resolved version in brackets, which may differ (name `v0.90.0` can resolve to
/// `[0.90.2]`).
pub(crate) fn default_env_name_for_version(requested: Option<&str>) -> String {
    match requested {
        None => "latest".to_string(),
        Some(v) if is_latest_spec(v) => "latest".to_string(),
        Some(v) => format!("v{}", strip_v_prefix(v)),
    }
}

/// Resolve, validate, and dedup-check a new environment's name (shared by the
/// native and container `new` paths). When no name is given it is derived from
/// `requested_version` (see `default_env_name_for_version`). An existing
/// environment of the same name is an error -- `new` never modifies an existing
/// env (use `modify`, or remove it first).
pub(crate) fn resolve_new_env_name(
    scope: Scope,
    name: Option<String>,
    requested_version: Option<&str>,
) -> Result<String> {
    let env_name = name.unwrap_or_else(|| default_env_name_for_version(requested_version));
    if env_name.is_empty() {
        return Err(ManagerError::EnvError("Environment name cannot be empty".to_string()));
    }
    environment::validate_env_name(&env_name)?;
    if cfg::env_config_path(scope, &env_name).is_file()
        || cfg::env_config_path_legacy_json(scope, &env_name).is_file()
    {
        return Err(ManagerError::EnvError(format!(
            "Environment '{env_name}' already exists. Change it with \
             'mim modify --env {env_name} ...', or remove it first with \
             'mim rm {env_name}'."
        )));
    }
    Ok(env_name)
}

/// Fail unless this process can write the system scope: both its config tree
/// and its data tree, since system environments keep state in each.
pub(crate) fn check_system_write_access() -> Result<()> {
    for dir in [cfg::config_dir(Scope::System), cfg::data_dir(Scope::System)] {
        if !cfg::dir_writable(&dir) {
            return Err(ManagerError::ConfigPermissionDenied(format!(
                "{}. System-scope operations require root. Re-run with sudo",
                dir.display()
            )));
        }
    }
    Ok(())
}

/// Refuse a command that changes environment `name` in `scope` when the caller
/// cannot write that scope. Called before any side effect, so a refused command
/// leaves nothing half-applied. Anyone may use a system environment; only
/// whoever can write it may change it.
pub(crate) fn require_env_writable(scope: Scope, name: &str, action: &str) -> Result<()> {
    if scope == Scope::Local {
        return Ok(());
    }
    check_system_write_access().map_err(|_| {
        ManagerError::ConfigPermissionDenied(format!(
            "'{name}' is a system environment; {action} changes it and requires root. \
             Re-run with sudo, or ask an administrator"
        ))
    })
}

/// Resolve an environment by explicit `--env` name or fall back to the default
/// environment.
pub(crate) fn resolve_env_or_default(name: Option<String>) -> Result<(String, Scope, EnvironmentConfig)> {
    let (n, scope, ec) = match name {
        Some(n) => {
            let scope = cfg::find_env_scope(&n)?;
            let ec = cfg::read_env_config(scope, &n)?;
            (n, scope, ec)
        }
        None => environment::resolve_default_environment()?,
    };
    // ENV-6
    if let Some(command) = crate::changing::interrupted(scope, &n) {
        eprintln!("{}", crate::changing::interrupted_warning(&n, &command));
    }
    Ok((n, scope, ec))
}

/// The container engine a config names, if any. A config whose default
/// backend is native names none, so a container environment created on a host
/// that cannot run native ones falls through to auto-detection rather than
/// failing on the stale default.
pub(crate) fn configured_container_engine(backend: Option<Backend>) -> Option<ContainerEngine> {
    backend.and_then(|b| b.container_engine())
}

/// What `rm <name>` took away: where it was, and the host home it mounted,
/// which `rm` never deletes.
pub(crate) struct Removed {
    pub scope: Scope,
    pub kept_home: Option<String>,
}

/// `rm <name>`, in the system scope only with `system`, else in the scope
/// `name` resolves to. ENV-2: a name with files but no record is a remnant
/// of a failed `new`, and is removed as one.
pub(crate) fn remove_named(name: &str, system: bool) -> Result<Removed> {
    validate_env_name(name)?;
    let scopes = if system { vec![Scope::System] } else { vec![Scope::Local, Scope::System] };
    let remnant_scope = scopes.into_iter().find(|s| crate::creating::remnant(*s, name) != crate::creating::Remnant::None);
    let found = if system { Ok(Scope::System) } else { cfg::find_env_scope(name) };
    let writable = |scope: Scope| if scope == Scope::System && !system { check_system_write_access() } else { Ok(()) };
    if let (Err(_), Some(scope)) = (&found, remnant_scope) {
        writable(scope)?;
        crate::creating::remove_remnant(scope, name)?;
        return Ok(Removed { scope, kept_home: None });
    }
    let scope = found?;
    writable(scope)?;
    let ec = cfg::read_env_config(scope, name).map_err(|_| ManagerError::EnvironmentNotFound(name.to_string()))?;
    // Clears the default tag if it matched.
    remove_environment(ec.backend.container_engine(), scope, name)?;
    Ok(Removed { scope, kept_home: ec.mount_home.clone() })
}

/// What `nuke` removes from one scope: each environment it can read, with
/// its engine (none for native) and the host home it mounts, and with
/// `images` the base images they were built from.
pub(crate) struct NukePlan {
    pub envs: Vec<(String, Option<ContainerEngine>, Option<String>)>,
    pub base_images: Vec<(ContainerEngine, String)>,
}

/// Plan `nuke` of `scope`, read before anything is removed, since removal
/// deletes the configurations.
pub(crate) fn nuke_plan(scope: Scope, images: bool) -> NukePlan {
    let mut plan = NukePlan { envs: Vec::new(), base_images: Vec::new() };
    for name in cfg::list_env_names(scope) {
        let Ok(ec) = cfg::read_env_config(scope, &name) else { continue };
        let engine = ec.backend.container_engine();
        if let (true, Some(engine)) = (images, engine) {
            plan.base_images.push((engine, ec.base_image.clone()));
            plan.base_images.extend(ec.original_image.clone().map(|orig| (engine, orig)));
        }
        plan.envs.push((name, engine, ec.mount_home.clone()));
    }
    plan
}

/// After `nuke`, the base images to remove and those kept because a
/// remaining environment uses them.
pub(crate) fn base_images_after_nuke(planned: &[(ContainerEngine, String)]) -> (Vec<(ContainerEngine, String)>, Vec<String>) {
    let still_used = images_in_use();
    let mut kept: Vec<String> = planned.iter().map(|(_, i)| i.clone()).filter(|i| still_used.contains(i)).collect();
    kept.sort();
    kept.dedup();
    (images_to_remove(planned, &still_used), kept)
}

/// The base images `nuke --images` may remove: those of the removed
/// environments, each in its own engine's store, that no remaining environment
/// still references. Only the OCI engines keep a store of pulled images.
pub(crate) fn images_to_remove(
    removed: &[(ContainerEngine, String)],
    still_used: &HashSet<String>,
) -> Vec<(ContainerEngine, String)> {
    let mut out: Vec<(ContainerEngine, String)> = Vec::new();
    for (engine, image) in removed {
        if engine.is_oci() && !still_used.contains(image) && !out.contains(&(*engine, image.clone())) {
            out.push((*engine, image.clone()));
        }
    }
    out
}

/// Every image an environment refers to, in every scope this user can read.
pub(crate) fn images_in_use() -> HashSet<String> {
    let mut used = HashSet::new();
    for scope in [Scope::Local, Scope::System] {
        for name in cfg::list_env_names(scope) {
            if let Ok(ec) = cfg::read_env_config(scope, &name) {
                used.insert(ec.base_image.clone());
                used.extend(ec.original_image.clone());
                used.extend(ec.built_image.clone());
            }
        }
    }
    used
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Setting the user's default records only the default: the engine
    /// still comes from the machine-wide config, as it changes. A user's
    /// config that cannot be read is an error, and is left as it is.
    #[test]
    fn a_users_default_leaves_the_system_engine_to_the_system() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        let ec = EnvironmentConfig::new_backend(
            "e".to_string(), Backend::Native, String::new(), None, None, Vec::new(), Vec::new(),
        );
        cfg::write_env_config(Scope::Local, "e", &ec).unwrap();
        let system = |backend| Config { default_env: None, backend: Some(backend) };
        cfg::write_config(&cfg::config_path(Scope::System), &system(Backend::Container(ContainerEngine::Docker)))
            .unwrap();
        set_default_environment("e", Scope::Local).unwrap();
        assert_eq!(cfg::active_backend(), Some(Backend::Container(ContainerEngine::Docker)));
        cfg::write_config(&cfg::config_path(Scope::System), &system(Backend::Native)).unwrap();
        assert_eq!(cfg::active_backend(), Some(Backend::Native), "the system's change shows");
        assert_eq!(effective_default(), Some(("e".to_string(), Scope::Local)));
        clear_default_environment(Scope::Local).unwrap();
        assert_eq!(cfg::active_backend(), Some(Backend::Native));

        let local = cfg::config_path(Scope::Local);
        fs::write(&local, "engine: [").unwrap();
        assert!(set_default_environment("e", Scope::Local).is_err());
        assert!(clear_default_environment(Scope::Local).is_err());
        assert_eq!(fs::read_to_string(&local).unwrap(), "engine: [", "left as it is");
    }

    /// `rm` removes a named environment, keeping its mounted home, and a
    /// remnant of a failed `new` as one; a name with neither is not found.
    #[test]
    fn rm_removes_an_environment_or_its_remnant() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        let mut ec = EnvironmentConfig::new_backend(
            "e".to_string(), Backend::Native, String::new(), None, None, Vec::new(), Vec::new(),
        );
        let home = roots.path().join("home");
        fs::create_dir_all(&home).unwrap();
        ec.mount_home = Some(home.display().to_string());
        cfg::write_env_config(Scope::Local, "e", &ec).unwrap();
        let removed = remove_named("e", false).unwrap();
        assert_eq!((removed.scope, removed.kept_home), (Scope::Local, Some(home.display().to_string())));
        assert!(home.is_dir(), "the mounted home is kept");
        assert!(cfg::find_env_scope("e").is_err());
        fs::create_dir_all(cfg::env_data_dir(Scope::Local, "r")).unwrap();
        let removed = remove_named("r", false).unwrap();
        assert_eq!((removed.scope, removed.kept_home), (Scope::Local, None));
        assert!(!cfg::env_data_dir(Scope::Local, "r").exists());
        assert!(matches!(remove_named("gone", false), Err(ManagerError::EnvironmentNotFound(_))));
        assert!(remove_named("../x", false).is_err());
    }

    /// `nuke --images` plans each environment's base images, and keeps one a
    /// remaining environment still uses.
    #[test]
    fn nuke_keeps_a_base_image_another_environment_uses() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        for (name, image) in [("a", "img:a"), ("b", "img:shared"), ("c", "img:shared")] {
            let mut ec = EnvironmentConfig::new_backend(
                name.to_string(), Backend::Container(ContainerEngine::Docker), image.to_string(), None, None,
                Vec::new(), Vec::new(),
            );
            if name == "a" {
                ec.original_image = Some("img:orig".to_string());
            }
            cfg::write_env_config(Scope::Local, name, &ec).unwrap();
        }
        let plan = nuke_plan(Scope::Local, true);
        assert_eq!(plan.envs.len(), 3);
        assert_eq!(nuke_plan(Scope::Local, false).base_images, []);
        cfg::write_env_config(
            Scope::System,
            "keeps",
            &EnvironmentConfig::new_backend(
                "keeps".to_string(), Backend::Container(ContainerEngine::Docker), "img:shared".to_string(), None,
                None, Vec::new(), Vec::new(),
            ),
        )
        .unwrap();
        for (name, _, _) in &plan.envs {
            fs::remove_dir_all(cfg::env_config_dir(Scope::Local, name)).unwrap();
        }
        let (remove, kept) = base_images_after_nuke(&plan.base_images);
        assert!(remove.contains(&(ContainerEngine::Docker, "img:a".to_string())));
        assert!(remove.contains(&(ContainerEngine::Docker, "img:orig".to_string())));
        assert!(!remove.iter().any(|(_, i)| i == "img:shared"));
        assert_eq!(kept, ["img:shared"]);
    }

    /// PROV-11: an environment marked for rebuild is refused, naming the fix.
    #[test]
    fn an_environment_marked_for_rebuild_is_refused() {
        let mut ec = EnvironmentConfig::new_backend(
            "e".to_string(), Backend::Native, String::new(), None, None, Vec::new(), Vec::new(),
        );
        assert!(require_built("e", &ec).is_ok());
        ec.rebuild_required = Some("is old".to_string());
        let e = require_built("e", &ec).unwrap_err().to_string();
        assert!(e.contains("is old") && e.contains("mim update --env e"), "{e}");
    }
    use crate::test_fixtures::add_env;
    use crate::test_fixtures::write_default;
    use crate::test_fixtures::ScopeFixture;
    use crate::test_fixtures::running_as_root;
    use std::path::Path;

    #[test]
    fn env_image_tag_is_name_derived_and_scoped() {
        let uid = nix::unistd::getuid();
        assert_eq!(env_image_tag(Scope::Local, "myenv"), format!("localhost/morloc-env:u{uid}-myenv"));
        assert_eq!(env_image_tag(Scope::System, "myenv"), "localhost/morloc-env:system-myenv");
    }

    #[test]
    fn env_names_are_ascii_and_start_with_a_letter_or_digit() {
        for ok in ["foo", "Foo", "v0.98.0", "a-b_c.d", "9", &"a".repeat(MAX_ENV_NAME_LEN)] {
            assert!(validate_env_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", "ni\u{f1}o", ".x", "-x", "_x", "a b", "a/b", &"a".repeat(MAX_ENV_NAME_LEN + 1)] {
            assert!(validate_env_name(bad).is_err(), "{bad}");
        }
    }

    /// Docker's repository grammar: lowercase alphanumeric runs joined by one
    /// of `.`, `_`, `__` or a run of `-`.
    fn is_repo_component(s: &str) -> bool {
        let mut prev_alnum = false;
        let mut sep = String::new();
        for c in s.chars() {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                if !sep.is_empty() {
                    let legal = sep.chars().all(|c| c == '-') || matches!(sep.as_str(), "." | "_" | "__");
                    if !legal || !prev_alnum {
                        return false;
                    }
                    sep.clear();
                }
                prev_alnum = true;
            } else if "-_.".contains(c) {
                if !prev_alnum && sep.is_empty() {
                    return false;
                }
                sep.push(c);
            } else {
                return false;
            }
        }
        prev_alnum && sep.is_empty()
    }

    #[test]
    fn every_valid_env_name_makes_a_valid_image_repository() {
        for name in ["foo", "MyEnv", "a-", "a_.b", "a..b", "a__b", "a---b", "A_", "v0.98.0", "X9"] {
            assert!(validate_env_name(name).is_ok(), "{name}");
            let repo = format!("morloc-{}", image_repo_component(name));
            assert!(is_repo_component(&repo), "{name} -> {repo}");
        }
        assert_eq!(image_repo_component("foo"), "foo");
        assert_ne!(image_repo_component("Foo"), image_repo_component("foo"));
        assert_ne!(image_repo_component("a-b."), image_repo_component("a-b"));
    }

    #[test]
    fn relocate_path_moves_only_paths_under_the_old_root() {
        let old = Path::new("/data/environments/old");
        let new = Path::new("/data/environments/new");
        assert_eq!(
            relocate_path("/data/environments/old/sif/base.sif", old, new).as_deref(),
            Some("/data/environments/new/sif/base.sif")
        );
        // A sibling whose name merely starts with the old name is not under it.
        assert_eq!(relocate_path("/data/environments/older/base.sif", old, new), None);
        assert_eq!(relocate_path("/elsewhere/base.sif", old, new), None);
    }

    #[test]
    fn local_default_follows_a_local_rename() {
        assert!(default_pointer_follows(Scope::Local, Scope::Local, false));
        // Even when a system env of the old name remains: the local pointer
        // resolved local-first, to the env that moved.
        assert!(default_pointer_follows(Scope::Local, Scope::Local, true));
    }

    #[test]
    fn local_default_follows_a_system_rename_only_when_unshadowed() {
        assert!(default_pointer_follows(Scope::Local, Scope::System, false));
        // A local env of the old name is what the pointer named; leave it.
        assert!(!default_pointer_follows(Scope::Local, Scope::System, true));
    }

    #[test]
    fn system_default_follows_only_a_system_rename() {
        assert!(default_pointer_follows(Scope::System, Scope::System, false));
        assert!(default_pointer_follows(Scope::System, Scope::System, true));
        assert!(!default_pointer_follows(Scope::System, Scope::Local, false));
        assert!(!default_pointer_follows(Scope::System, Scope::Local, true));
    }

    fn make_env(scope: Scope, name: &str) {
        let ec = EnvironmentConfig::new_backend(
            name.to_string(), Backend::Native, String::new(), None, None, Vec::new(), Vec::new(),
        );
        config::write_env_config(scope, name, &ec).unwrap();
    }

    fn pointer(scope: Scope) -> Option<String> {
        config::read_config::<Config>(&config::config_path(scope)).ok()?.default_env
    }

    /// ENV-5: removing an environment clears only the defaults that named it;
    /// a local default naming a system environment survives removing (or
    /// nuking) local ones.
    #[test]
    fn removal_clears_only_the_defaults_that_named_the_environment() {
        let tmp = tempfile::tempdir().unwrap();
        config::test_roots::set(tmp.path());
        make_env(Scope::System, "y");
        set_default_environment("y", Scope::Local).unwrap();
        make_env(Scope::Local, "z");
        set_default_environment("z", Scope::System).unwrap();
        remove_environment(None, Scope::Local, "z").unwrap();
        assert_eq!(pointer(Scope::Local).as_deref(), Some("y"));
        assert_eq!(pointer(Scope::System), None);
        remove_environment(None, Scope::System, "y").unwrap();
        assert_eq!(pointer(Scope::Local), None);
    }

    /// ENV-7: removing a native environment stops its server.
    #[test]
    fn removal_stops_a_native_server() {
        use std::os::unix::process::CommandExt;
        let tmp = tempfile::tempdir().unwrap();
        config::test_roots::set(tmp.path());
        make_env(Scope::Local, "srv");
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "sleep 60"]).process_group(0);
        let mut child = cmd.spawn().unwrap();
        let pid = child.id();
        let record = ServeRuntime {
            mcp: Vec::new(),
            api: vec!["m".to_string()],
            eval: false,
            host: "127.0.0.1".to_string(),
            port: 9000,
            token_required: false,
            handle: crate::serve::leader::native_serve_handle(pid),
        };
        config::write_serve_runtime(Scope::Local, "srv", &record).unwrap();
        remove_environment(None, Scope::Local, "srv").unwrap();
        use std::os::unix::process::ExitStatusExt;
        let status = child.wait().unwrap();
        assert!(status.signal().is_some(), "the server was not stopped: {status}");
    }

    /// ENV-7: read-only directories of the caller's own (a Go module cache,
    /// say) do not stop a removal.
    #[test]
    fn removal_deletes_read_only_directories_it_owns() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        config::test_roots::set(tmp.path());
        make_env(Scope::Local, "ro");
        let locked = config::env_data_dir(Scope::Local, "ro").join("home/go/pkg/mod");
        fs::create_dir_all(&locked).unwrap();
        fs::write(locked.join("f"), "").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        remove_environment(None, Scope::Local, "ro").unwrap();
        assert!(!config::env_data_dir(Scope::Local, "ro").exists());
        assert!(!config::env_config_path(Scope::Local, "ro").exists());
    }

    #[test]
    fn an_install_reports_what_it_added_by_module_name() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("exe");
        std::fs::create_dir_all(exe.join("dna")).unwrap();
        let before = installed_program_names(dir.path());
        assert_eq!(before.iter().map(String::as_str).collect::<Vec<_>>(), ["dna"]);

        // A second program appears; a rebuild of the first does not.
        std::fs::create_dir_all(exe.join("util")).unwrap();
        let after = installed_program_names(dir.path());
        let new: Vec<&str> = after.difference(&before).map(String::as_str).collect();
        assert_eq!(new, ["util"]);
    }

    #[test]
    fn an_environment_with_no_program_database_lists_nothing() {
        // A fresh environment, or one whose programs were never built: the
        // absence is not an error, it is an empty set.
        let dir = tempfile::tempdir().unwrap();
        assert!(installed_program_names(dir.path()).is_empty());
    }

    #[test]
    fn default_env_name_tracks_requested_version() {
        // No version tracks latest -> a rolling `latest` env.
        assert_eq!(default_env_name_for_version(None), "latest");
        assert_eq!(default_env_name_for_version(Some("latest")), "latest");
        assert_eq!(default_env_name_for_version(Some("LATEST")), "latest");
        // A concrete version is prefixed with `v`; an existing `v` is not doubled.
        assert_eq!(default_env_name_for_version(Some("0.90.0")), "v0.90.0");
        assert_eq!(default_env_name_for_version(Some("v0.90.0")), "v0.90.0");
        assert_eq!(default_env_name_for_version(Some(" 0.90.0 ")), "v0.90.0");
        // Names are valid env names (alphanumeric + dots).
        assert!(environment::validate_env_name(&default_env_name_for_version(Some("0.90.0"))).is_ok());
    }

    #[test]
    fn a_system_environment_is_writable_only_by_who_can_write_its_trees() {
        if running_as_root() {
            return;
        }
        let _open = ScopeFixture::new(false);
        assert!(require_env_writable(Scope::System, "sys", "x").is_ok());
        drop(_open);
        let _locked = ScopeFixture::new(true);
        let err = require_env_writable(Scope::System, "sys", "`mim install`").unwrap_err();
        assert!(err.to_string().contains("system environment"), "{err}");
        assert!(require_env_writable(Scope::Local, "sys", "x").is_ok());
    }

    /// The data tree alone being read-only (a config tree a group may write)
    /// still refuses: system environments keep state in both.
    #[test]
    fn a_read_only_system_data_tree_refuses_writes() {
        if running_as_root() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let f = ScopeFixture::new(false);
        let data = f.tmp.path().join("system").join("data");
        fs::set_permissions(&data, fs::Permissions::from_mode(0o555)).unwrap();
        assert!(check_system_write_access().is_err());
    }

    /// A config left saying `native` from another host names no container
    /// engine, so creating a container environment auto-detects one instead of
    /// failing on the stale default.
    #[test]
    fn a_native_default_names_no_container_engine() {
        assert_eq!(configured_container_engine(Some(Backend::Native)), None);
        let podman = Backend::Container(ContainerEngine::Podman);
        assert_eq!(configured_container_engine(Some(podman)), Some(ContainerEngine::Podman));
        assert_eq!(configured_container_engine(None), None);
    }

    /// A base image a remaining environment uses is kept, each removed one goes
    /// from its own engine's store, and Apptainer has no store to clean.
    #[test]
    fn nuke_removes_only_base_images_nothing_else_uses() {
        let removed = vec![
            (ContainerEngine::Docker, "ubuntu:24.04".to_string()),
            (ContainerEngine::Podman, "debian:bookworm-slim".to_string()),
            (ContainerEngine::Podman, "debian:bookworm-slim".to_string()),
            (ContainerEngine::Docker, "shared:1".to_string()),
            (ContainerEngine::Apptainer, "/sif/base.sif".to_string()),
        ];
        let still_used: HashSet<String> = ["shared:1".to_string()].into_iter().collect();
        assert_eq!(
            images_to_remove(&removed, &still_used),
            vec![
                (ContainerEngine::Docker, "ubuntu:24.04".to_string()),
                (ContainerEngine::Podman, "debian:bookworm-slim".to_string()),
            ]
        );
    }

    /// What `ls` and `info` mark as the default is what a command with no
    /// --env runs in: a personal config with no default (or a stale one)
    /// falls through to the machine-wide default.
    #[test]
    fn the_displayed_default_is_the_one_commands_use() {
        let _f = ScopeFixture::new(false);
        write_default(Scope::System, Some("sys"));
        write_default(Scope::Local, None);
        assert_eq!(environment::effective_default(), Some(("sys".to_string(), Scope::System)));
        assert_eq!(environment::default_in(Scope::System).as_deref(), Some("sys"));
        assert_eq!(environment::default_in(Scope::Local), None);
        let (name, scope, _) = environment::resolve_default_environment().unwrap();
        assert_eq!((name.as_str(), scope), ("sys", Scope::System));

        write_default(Scope::Local, Some("gone"));
        assert_eq!(environment::effective_default(), Some(("sys".to_string(), Scope::System)));

        // A personal environment of the same name is the one that runs.
        add_env(Scope::Local, "sys");
        assert_eq!(environment::effective_default(), Some(("sys".to_string(), Scope::Local)));
        assert_eq!(environment::default_in(Scope::System), None);
    }
}
