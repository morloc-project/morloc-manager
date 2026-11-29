//! Creating an environment: the native and container paths of `mim new`, and
//! the guard that makes creation all or nothing.
//!
//! ENV-2: an environment exists exactly when its configuration record does.
//! A `new` writes a marker first and holds a lock on it; if the `new` fails,
//! is interrupted or panics, its guard removes everything it created before
//! mim returns. A remnant left by a killed `new` is listed by `ls` and removed
//! by `rm` or by the next `new` of that name.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use nix::sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal};
use serde::{Deserialize, Serialize};

use crate::config as cfg;
use crate::error::{ManagerError, Result};
use crate::types::{ContainerEngine, Scope};
use crate::types::EnvironmentConfig;
use crate::types::EnvInputs;
use crate::types::Config;
use crate::environment;
use crate::doctor;
use crate::inputs::SnapshotPlan;
use crate::environment::resolve_new_env_name;
use crate::cert;
use crate::requirements::parse_lang_pins;
use crate::envlock::adopted_env_lock;
use crate::materialize::native::materialize_native_env;
use crate::types::Version;
use crate::inputs::deposit_env_snapshots;
use crate::provision;
use crate::types::Backend;
use crate::types::LocalRuntimeConfig;
use crate::arch;
use crate::materialize::image::warn_if_emulated;
use crate::config::install_env_flagfile;
use crate::paths::resolve_mount_home;
use crate::dotfiles::apply_dotfiles;
use crate::materialize::image::build_requirement_derived_image;
use crate::runtime_source::resolve_dev_source;
use crate::provision::resolve_stdlib_version;
use crate::materialize::image::build_dev_container_image;
use crate::types::DevConfig;
use crate::runtime_source::stage_dev_agent;
use crate::refusal::{refuse, Setting, Substrate};

const MARKER: &str = ".creating";

/// What a `new` in progress may have created besides its two directories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Marker {
    pid: u32,
    #[serde(default)]
    id: String,
    #[serde(default)]
    engine: Option<ContainerEngine>,
    #[serde(default)]
    image: Option<String>,
    #[serde(default)]
    volume: Option<String>,
}

/// The state of a name with no configuration record.
#[derive(Debug, PartialEq, Eq)]
pub enum Remnant {
    /// Nothing is on disk for the name.
    None,
    /// A `new` that died left this behind.
    Incomplete,
    /// A `new` is creating it now.
    Busy,
    /// Files with no marker, from a mim older than the marker.
    Unmarked,
    /// A marker this user cannot open or lock.
    Unreadable,
}

fn marker_path(scope: Scope, name: &str) -> PathBuf {
    cfg::env_config_dir(scope, name).join(MARKER)
}

fn has_record(scope: Scope, name: &str) -> bool {
    cfg::env_config_path(scope, name).is_file() || cfg::env_config_path_legacy_json(scope, name).is_file()
}

pub(crate) fn try_lock(path: &Path, create: bool) -> Result<Option<Flock<File>>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .open(path)
        .map_err(|e| ManagerError::EnvError(format!("cannot open {}: {e}", path.display())))?;
    match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(lock) => Ok(Some(lock)),
        Err((_, Errno::EAGAIN)) => Ok(None),
        Err((_, e)) => Err(ManagerError::EnvError(format!("cannot lock {}: {e}", path.display()))),
    }
}

/// Classify `name` in `scope`. An environment with a record is `None`.
pub fn remnant(scope: Scope, name: &str) -> Remnant {
    if has_record(scope, name) {
        return Remnant::None;
    }
    let marker = marker_path(scope, name);
    if marker.is_file() {
        return match try_lock(&marker, false) {
            Ok(Some(_)) => Remnant::Incomplete,
            Ok(None) => Remnant::Busy,
            Err(_) => Remnant::Unreadable,
        };
    }
    if fs::symlink_metadata(cfg::env_config_dir(scope, name)).is_ok() {
        Remnant::Unmarked
    } else {
        Remnant::None
    }
}

fn read_marker(path: &Path) -> Option<Marker> {
    fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok())
}

/// Every name in `scope` that has files on disk but no record.
pub fn list_remnants(scope: Scope) -> Vec<(String, Remnant)> {
    let mut names = std::collections::BTreeSet::new();
    if let Ok(entries) = fs::read_dir(cfg::config_dir(scope).join("environments")) {
        for e in entries.flatten() {
            if let Ok(n) = e.file_name().into_string() {
                names.insert(n);
            }
        }
    }
    names
        .into_iter()
        .map(|n| {
            let r = remnant(scope, &n);
            (n, r)
        })
        .filter(|(_, r)| *r != Remnant::None)
        .collect()
}

/// Remove what a `new` of `name` left behind: its engine objects as its
/// marker names them, then its data and configuration directories. Refused
/// while a `new` holds the marker.
pub fn remove_remnant(scope: Scope, name: &str) -> Result<()> {
    let path = marker_path(scope, name);
    // The lock first: a `new` that commits meanwhile has written its record,
    // which the check below then sees.
    let _lock = if path.is_file() {
        match try_lock(&path, false)? {
            Some(lock) => Some(lock),
            None => return Err(busy(name)),
        }
    } else {
        None
    };
    if has_record(scope, name) {
        return Err(ManagerError::EnvError(format!("'{name}' is an environment, not a remnant")));
    }
    let marker = read_marker(&path);
    remove_created(scope, name, marker.as_ref())
}

fn busy(name: &str) -> ManagerError {
    ManagerError::EnvError(format!("another `mim new` is creating '{name}' now"))
}

/// The engine objects a marker names, as (engine, kind, name).
fn engine_objects(marker: Option<&Marker>) -> Vec<(ContainerEngine, &'static str, String)> {
    let Some(Marker { engine: Some(engine), image, volume, .. }) = marker else { return Vec::new() };
    if !engine.is_oci() {
        return Vec::new();
    }
    let image = image.iter().map(|i| (*engine, "image", i.clone()));
    let volume = volume.iter().map(|v| (*engine, "volume", v.clone()));
    image.chain(volume).collect()
}

fn remove_engine_objects(marker: Option<&Marker>) -> Result<()> {
    for (engine, kind, object) in engine_objects(marker) {
        crate::environment::remove_engine_object(engine, kind, &object, || match kind {
            "image" => {
                crate::container::remove_image(engine, &object);
            }
            _ => {
                let _ = crate::container::volume_remove(engine, &object);
            }
        })?;
    }
    Ok(())
}

fn remove_created(scope: Scope, name: &str, marker: Option<&Marker>) -> Result<()> {
    remove_engine_objects(marker)?;
    // A `new` with no id kept its data under its name.
    let id = marker
        .map(|m| m.id.clone())
        .filter(|id| cfg::valid_env_id(id))
        .or_else(|| cfg::env_id(scope, name).ok())
        .unwrap_or_else(|| name.to_string());
    crate::environment::remove_tree(&cfg::env_data_dir_of(scope, &id), name)?;
    crate::environment::remove_tree(&cfg::env_config_dir(scope, name), name)
}

/// The `new` must fail at its commit.
pub(crate) static INTERRUPTED: AtomicBool = AtomicBool::new(false);
/// A SIGINT arrived; it is raised again once the default is restored.
static SIGINT_SEEN: AtomicBool = AtomicBool::new(false);

extern "C" fn note_interrupt(_: nix::libc::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
    SIGINT_SEEN.store(true, Ordering::SeqCst);
}

/// SIGINT, deferred: a handler (reset to the default in every child at exec)
/// records it, the tty's SIGINT ends the children, and their failure unwinds
/// into the guard. Once the guard is done the signal is raised again, so mim
/// still dies of it. SIGTERM reaches only mim, so it keeps its default: a
/// `new` killed by it leaves a marked remnant.
struct DeferredSignals {
    previous: Option<SigAction>,
}

impl DeferredSignals {
    fn install() -> Self {
        let action = SigAction::new(SigHandler::Handler(note_interrupt), SaFlags::SA_RESTART, SigSet::empty());
        SIGINT_SEEN.store(false, Ordering::SeqCst);
        // SAFETY: the handler only stores to atomics.
        DeferredSignals { previous: unsafe { sigaction(Signal::SIGINT, &action) }.ok() }
    }
}

impl Drop for DeferredSignals {
    fn drop(&mut self) {
        if let Some(old) = self.previous.take() {
            // SAFETY: restores the disposition saved by `install`.
            let _ = unsafe { sigaction(Signal::SIGINT, &old) };
            if SIGINT_SEEN.swap(false, Ordering::SeqCst) {
                let _ = nix::sys::signal::raise(Signal::SIGINT);
            }
        }
    }
}

/// Held for the whole of a `new`. Dropped without `commit`, it removes what
/// the `new` created.
pub struct NewEnvGuard {
    scope: Scope,
    name: String,
    marker: Marker,
    lock: Option<Flock<File>>,
    _signals: DeferredSignals,
}

impl NewEnvGuard {
    /// Start creating `name`. A remnant of an earlier `new` is removed first;
    /// unmarked files from an older mim are refused.
    pub fn begin(scope: Scope, name: &str, engine: Option<ContainerEngine>) -> Result<Self> {
        let exists = || ManagerError::EnvError(format!("Environment '{name}' already exists."));
        if has_record(scope, name) {
            return Err(exists());
        }
        match remnant(scope, name) {
            Remnant::None => {}
            Remnant::Busy => return Err(busy(name)),
            Remnant::Unreadable => {
                return Err(ManagerError::EnvError(format!(
                    "cannot inspect what an earlier `mim new {name}` left in {}",
                    cfg::env_config_dir(scope, name).display()
                )))
            }
            Remnant::Incomplete => {
                eprintln!("Removing what an earlier `mim new {name}` left behind...");
                remove_remnant(scope, name)?;
            }
            Remnant::Unmarked => {
                return Err(ManagerError::EnvError(format!(
                    "files from an earlier `mim new {name}` remain in {}. \
                     Remove them with `mim rm {name}`, then retry.",
                    cfg::env_config_dir(scope, name).display()
                )))
            }
        }
        let config_dir = cfg::env_config_dir(scope, name);
        fs::create_dir_all(&config_dir)
            .map_err(|e| ManagerError::EnvError(format!("cannot create {}: {e}", config_dir.display())))?;
        let oci = engine.filter(|e| e.is_oci());
        let id = cfg::new_env_id()?;
        let marker = Marker {
            pid: std::process::id(),
            engine,
            image: oci.map(|_| crate::environment::env_image_tag(scope, &id)),
            volume: oci.map(|_| crate::paths::prefix_volume(&cfg::env_data_dir_of(scope, &id))),
            id,
        };
        let path = marker_path(scope, name);
        let Some(mut lock) = try_lock(&path, true)? else {
            return Err(busy(name));
        };
        if has_record(scope, name) {
            return Err(exists());
        }
        let text = serde_json::to_string(&marker).unwrap_or_default();
        lock.set_len(0)
            .and_then(|()| lock.write_all(text.as_bytes()))
            .map_err(|e| ManagerError::EnvError(format!("cannot write {}: {e}", path.display())))?;
        cfg::write_env_id(scope, name, &marker.id)?;
        INTERRUPTED.store(false, Ordering::SeqCst);
        Ok(NewEnvGuard {
            scope,
            name: name.to_string(),
            marker,
            lock: Some(lock),
            _signals: DeferredSignals::install(),
        })
    }

    /// The record has been written: the environment exists. An interrupt
    /// received meanwhile fails the `new` instead.
    pub fn commit(mut self) -> Result<()> {
        if INTERRUPTED.load(Ordering::SeqCst) {
            return Err(ManagerError::EnvError("interrupted".to_string()));
        }
        if !has_record(self.scope, &self.name) {
            return Err(ManagerError::EnvError(format!(
                "the record of '{}' was not written",
                self.name
            )));
        }
        let _ = fs::remove_file(marker_path(self.scope, &self.name));
        self.lock = None;
        Ok(())
    }
}

impl Drop for NewEnvGuard {
    fn drop(&mut self) {
        if self.lock.is_none() {
            return;
        }
        let _ = fs::remove_file(cfg::env_config_path(self.scope, &self.name));
        match remove_created(self.scope, &self.name, Some(&self.marker)) {
            Ok(()) => eprintln!("Removed the partly created environment '{}'.", self.name),
            Err(e) => eprintln!(
                "Could not remove the partly created environment '{}' ({e}). \
                 `mim rm {}` removes it.",
                self.name, self.name
            ),
        }
    }
}

/// Persist a freshly created environment: its `--lang` inputs, its config, a
/// top-level config when none exists, and the "ready" banner. Shared by the
/// native and container `new` paths. When no default environment is set yet,
/// tag this new one as the default so the first env you create is usable with
/// bare (no `--env`) commands.
fn finalize_new_env(
    guard: NewEnvGuard,
    scope: Scope,
    ec: &EnvironmentConfig,
    lang_pins: Vec<(String, Option<String>)>,
    make_default: bool,
) -> Result<()> {
    cfg::write_env_inputs(scope, &ec.name, &EnvInputs { lang_pins })?;
    cfg::write_env_config(scope, &ec.name, ec)?;
    guard.commit()?;
    // The first environment's backend becomes the default.
    // The environment is made: a config this cannot read is left as it is.
    if cfg::active_backend().is_none() {
        if let Ok(cfg) = cfg::read_scope_config(scope) {
            cfg::write_config(&cfg::config_path(scope), &Config { backend: Some(ec.backend), ..cfg })?;
        }
    }
    // Tag this env as the default when the user asked (`--set-default` / the
    // interactive prompt), or when no default currently resolves. Use the
    // canonical resolver (not the raw tag) so a stale default pointing at a
    // deleted env is treated as "no default" -- matching how every command
    // resolves the default, and so the first working env you create is adopted.
    let has_default = environment::resolve_default_environment().is_ok();
    let adopt_default = make_default || !has_default;
    let kind = if ec.backend.is_native() { "Native" } else { "Container" };
    anstream::eprintln!("\x1b[1;32m{kind} environment '{}' is ready.\x1b[0m", ec.name);
    if adopt_default {
        // Best-effort: the env is already created and usable; a failure to write
        // the default tag must not turn a successful `new` into an error.
        if environment::set_default_environment(scope, &ec.name, scope).is_ok() {
            eprintln!("Set '{}' as the default environment.", ec.name);
        } else {
            eprintln!("Note: could not record '{}' as the default; set it with: mim modify --env {} --set-default", ec.name, ec.name);
        }
    } else {
        eprintln!("Make it the default with: mim modify --env {} --set-default", ec.name);
    }
    // Surface a broken conda extra (unresolved shared libs) LOUDLY at creation, so a
    // malformed package build is caught now, not by later running the tool. Shared by
    // every `new` backend; best-effort, never fails a successful create.
    doctor::warn_unloadable_extras(scope, &ec.name, ec);
    Ok(())
}

pub(crate) fn native_new(
    scope: Scope,
    name: Option<String>,
    lang: Vec<String>,
    conda_packages: Vec<String>,
    requested_version: Option<String>,
    local_runtime: Option<std::path::PathBuf>,
    cert_bundle: Option<String>,
    no_init: bool,
    make_default: bool,
    verbose: bool,
    snapshots: &SnapshotPlan,
) -> Result<()> {
    let env_name = resolve_new_env_name(scope, name, requested_version.as_deref())?;
    let guard = NewEnvGuard::begin(scope, &env_name, None)?;

    // Preflight + materialize the CA bundle before the solve, so the host
    // `pixi` process can trust it. Aborts on an unambiguous problem.
    let prepared = cert::prepare_for_env(scope, &env_name, cert_bundle.as_deref())?;

    // A new env has no installed programs yet; its toolchain is morloc's core
    // language-support table plus any `--lang` pins. Provisioning (inside
    // materialize) yields the concrete morloc version. `--morloc-version` pins
    // the release; omitted, it defaults to $MORLOC_RELEASE_TAG/latest. A
    // `--local-runtime` dir is adopted instead of any release.
    let lang_pins = parse_lang_pins(&lang);
    let morloc_version = if no_init {
        None
    } else {
        let data_dir = cfg::env_data_dir(scope, &env_name)?;
        let lock = adopted_env_lock(&data_dir)?;
        materialize_native_env(&lock, scope, &env_name, &[], &lang_pins, &conda_packages, requested_version.as_deref(), local_runtime.as_deref(), verbose)?
            .parse::<Version>()
            .ok()
    };

    // Deposit the default stdlib snapshot (for the just-provisioned version) plus
    // any --modules-file snapshots for on-demand resolution. Never installs
    // modules; the compiler pulls them at build time.
    let version_str = morloc_version.as_ref().map(ToString::to_string);
    deposit_env_snapshots(
        &provision::Trust::for_env(scope, &env_name),
        &cfg::env_data_dir(scope, &env_name)?,
        version_str.as_deref(),
        snapshots,
    )?;

    let mut ec = EnvironmentConfig::new_backend(
        env_name,
        Backend::Native,
        String::new(),
        None,
        morloc_version,
        Vec::new(),
        conda_packages,
    );
    if let Some(lr) = &local_runtime {
        ec = ec.with_local_runtime(LocalRuntimeConfig { source: lr.to_string_lossy().into_owned() });
    }
    if let Some(p) = prepared {
        p.apply_to(&mut ec);
    }
    finalize_new_env(guard, scope, &ec, lang_pins, make_default)
}

/// Create a container environment whose image is derived from its requirements
/// (a generated Dockerfile running pixi inside), rather than a pulled/recipe
/// image. Mirrors `native_new`; the run substrate is unchanged.
pub(crate) fn container_new_derived(
    scope: Scope,
    target: arch::ContainerTarget,
    name: Option<String>,
    lang: Vec<String>,
    system_packages: Vec<String>,
    conda_packages: Vec<String>,
    dotfiles: Option<String>,
    mount_home: Option<String>,
    shm_size: Option<String>,
    cert_bundle: Option<String>,
    base_image: String,
    requested_version: Option<String>,
    local_runtime: Option<std::path::PathBuf>,
    no_init: bool,
    make_default: bool,
    snapshots: &SnapshotPlan,
    flagfile: Option<&str>,
    build_flags: &[String],
) -> Result<()> {
    let engine = target.engine;
    if shm_size.is_some() {
        refuse(Substrate::of_engine(engine), Setting::ShmSize)?;
    }
    warn_if_emulated(target.arch);
    let env_name = resolve_new_env_name(scope, name, requested_version.as_deref())?;
    let guard = NewEnvGuard::begin(scope, &env_name, Some(engine))?;
    // The flag file goes in before the image build so its `build:` section
    // applies to the first build too.
    install_env_flagfile(scope, &env_name, flagfile)?;

    // Resolve the host home before the (multi-minute) image build, so a bad path
    // fails fast.
    let mount_home = match &mount_home {
        Some(raw) => Some(resolve_mount_home(
            raw,
            Some(engine),
            scope,
            &cfg::env_data_dir(scope, &env_name)?,
        )?),
        None => None,
    };

    // Preflight + materialize the CA bundle before the (host-side) pixi lock and
    // the image build stage it. Aborts on an unambiguous problem.
    let prepared = cert::prepare_for_env(scope, &env_name, cert_bundle.as_deref())?;

    // Seed the per-env home before the (multi-minute) image build so it exists
    // for hand-editing straight after `new`, and any --dotfiles error fails fast.
    // OCI only: apptainer inherits the host $HOME, so it has no env-owned home.
    if engine.is_oci() || dotfiles.is_some() {
        let data_dir = cfg::env_data_dir(scope, &env_name)?;
        if engine.is_oci() {
            cfg::ensure_env_home(&data_dir);
        }
        if let Some(src) = &dotfiles {
            apply_dotfiles(Some(engine), &data_dir, src)?;
        }
    }

    let lang_pins = parse_lang_pins(&lang);
    let (built_image, morloc_version) = if no_init {
        (None, None)
    } else {
        let data_dir = cfg::env_data_dir(scope, &env_name)?;
        let lock = adopted_env_lock(&data_dir)?;
        let (image, version) = build_requirement_derived_image(
            &lock, scope, &env_name, target, &[], &lang_pins, &system_packages, &conda_packages,
            requested_version.as_deref(), local_runtime.as_deref(), &base_image, build_flags,
        )?;
        (Some(image), version.parse::<Version>().ok())
    };

    // Deposit the default stdlib snapshot plus any --modules-file snapshots into
    // the env home (mounted into the container at $MORLOC_STATE) for on-demand
    // resolution; never installs modules.
    let version_str = morloc_version.as_ref().map(ToString::to_string);
    deposit_env_snapshots(
        &provision::Trust::for_env(scope, &env_name),
        &cfg::env_data_dir(scope, &env_name)?,
        version_str.as_deref(),
        snapshots,
    )?;

    let mut ec = EnvironmentConfig::new_backend(
        env_name,
        Backend::Container(engine),
        base_image,
        built_image,
        morloc_version,
        system_packages,
        conda_packages,
    );
    if let Some(lr) = &local_runtime {
        ec = ec.with_local_runtime(LocalRuntimeConfig { source: lr.to_string_lossy().into_owned() });
    }
    ec.mount_home = mount_home;
    ec.arch = Some(target.arch);
    if let Some(s) = shm_size {
        ec.shm_size = s;
    }
    if let Some(p) = prepared {
        p.apply_to(&mut ec);
    }
    finalize_new_env(guard, scope, &ec, lang_pins, make_default)
}

/// Create a DEV container environment: provision the tooling (image + pixi env)
/// around the mounted `source` tree, which the developer builds the compiler from.
/// Sibling of `container_new_derived`; records a `dev` block so
/// `run`/`serve`/`info`/`update` treat it as a dev env.
pub(crate) fn container_new_dev(
    scope: Scope,
    target: arch::ContainerTarget,
    name: Option<String>,
    source: String,
    lang: Vec<String>,
    system_packages: Vec<String>,
    conda_packages: Vec<String>,
    dotfiles: Option<String>,
    mount_home: Option<String>,
    shm_size: Option<String>,
    cert_bundle: Option<String>,
    base_image: String,
    requested_version: Option<String>,
    no_init: bool,
    make_default: bool,
    snapshots: &SnapshotPlan,
    flagfile: Option<&str>,
    build_flags: &[String],
) -> Result<()> {
    let engine = target.engine;
    // A dev env's tooling (the container image + baked toolchain + pixi env) is
    // provisioned only for docker/podman; the deepest funnel for the OCI-only
    // contract (native is rejected earlier; apptainer can reach here).
    refuse(Substrate::of_engine(engine), Setting::Dev)?;
    warn_if_emulated(target.arch);
    let source_path = resolve_dev_source(&source).map_err(ManagerError::EnvError)?;
    let source = source_path.to_string_lossy().into_owned();

    // A host typically has one dev env, so default its name to `dev` rather than
    // the version (matching the interactive default).
    let name = name.or_else(|| Some("dev".to_string()));
    let env_name = resolve_new_env_name(scope, name, requested_version.as_deref())?;
    let guard = NewEnvGuard::begin(scope, &env_name, Some(engine))?;
    install_env_flagfile(scope, &env_name, flagfile)?;
    // Resolve the host home before the image build, so a bad path fails fast.
    let mount_home = match &mount_home {
        Some(raw) => Some(resolve_mount_home(
            raw,
            Some(engine),
            scope,
            &cfg::env_data_dir(scope, &env_name)?,
        )?),
        None => None,
    };
    // Preflight + materialize the CA bundle before the image build.
    let prepared = cert::prepare_for_env(scope, &env_name, cert_bundle.as_deref())?;
    // Seed the per-env home (and any --dotfiles) before provisioning the tooling.
    let data_dir = cfg::env_data_dir(scope, &env_name)?;
    cfg::ensure_env_home(&data_dir);
    if let Some(src) = &dotfiles {
        apply_dotfiles(Some(engine), &data_dir, src)?;
    }
    let lang_pins = parse_lang_pins(&lang);

    let (built_image, morloc_version) = if no_init {
        (None, None)
    } else {
        let stdlib = resolve_stdlib_version(&provision::Trust::for_env(scope, &env_name), requested_version.as_deref())?;
        // A brand-new env has no installed programs yet, so no program specs.
        let data_dir = cfg::env_data_dir(scope, &env_name)?;
        let lock = adopted_env_lock(&data_dir)?;
        let image_tag = build_dev_container_image(
            &lock, scope, &env_name, target, &[], &source_path, &lang_pins, &system_packages,
            &conda_packages, &stdlib, &base_image, build_flags,
        )?;
        (Some(image_tag), stdlib.parse::<Version>().ok())
    };

    // Deposit the default stdlib snapshot plus any --modules-file snapshots into
    // the env home (mounted into the container at $MORLOC_STATE); never installs.
    let version_str = morloc_version.as_ref().map(ToString::to_string);
    deposit_env_snapshots(&provision::Trust::for_env(scope, &env_name), &data_dir, version_str.as_deref(), snapshots)?;

    let dev = DevConfig { source };

    let mut ec = EnvironmentConfig::new_backend(
        env_name,
        Backend::Container(engine),
        base_image,
        built_image,
        morloc_version,
        system_packages,
        conda_packages,
    )
    .with_dev(dev);
    ec.mount_home = mount_home;
    ec.arch = Some(target.arch);
    if let Some(s) = shm_size {
        ec.shm_size = s;
    }
    if let Some(p) = prepared {
        p.apply_to(&mut ec);
    }
    // Stage the dependency agent into the runtime-bin mount unless this was a
    // --no-init dry run (nothing to provision against yet).
    if !no_init {
        stage_dev_agent(scope, &ec.name, target.arch)?;
    }
    finalize_new_env(guard, scope, &ec, lang_pins, make_default)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    /// The interrupt flag is process-wide; these tests take turns with it.
    pub(crate) static SERIAL: Mutex<()> = Mutex::new(());

    fn roots() -> (std::sync::MutexGuard<'static, ()>, tempfile::TempDir) {
        let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        cfg::test_roots::set(tmp.path());
        (serial, tmp)
    }

    fn write_record(name: &str) {
        let path = cfg::env_config_path(Scope::Local, name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "name: x\n").unwrap();
    }

    /// No files of `name` remain, and no data directory at all.
    fn gone(name: &str) -> bool {
        let data = cfg::data_dir(Scope::Local).join("environments");
        !cfg::env_config_dir(Scope::Local, name).exists()
            && fs::read_dir(data).map_or(true, |d| d.count() == 0)
    }

    /// ENV-2: a `new` that fails after creating its data dir leaves nothing.
    #[test]
    fn a_failed_new_leaves_nothing_behind() {
        let (_s, _t) = roots();
        let guard = NewEnvGuard::begin(Scope::Local, "e", None).unwrap();
        let data = cfg::env_data_dir(Scope::Local, "e").unwrap();
        fs::create_dir_all(data.join("home")).unwrap();
        fs::write(data.join("home/.bashrc"), "x").unwrap();
        fs::write(cfg::env_config_dir(Scope::Local, "e").join("env.flags.yaml"), "x").unwrap();
        drop(guard);
        assert!(gone("e"));
        assert_eq!(remnant(Scope::Local, "e"), Remnant::None);
    }

    /// A committed `new` keeps everything but its marker; a commit with no
    /// record fails.
    #[test]
    fn a_committed_new_keeps_its_files_and_drops_its_marker() {
        let (_s, _t) = roots();
        let guard = NewEnvGuard::begin(Scope::Local, "f", None).unwrap();
        assert!(guard.commit().is_err());
        assert!(gone("f"));
        let guard = NewEnvGuard::begin(Scope::Local, "e", None).unwrap();
        fs::create_dir_all(cfg::env_data_dir(Scope::Local, "e").unwrap()).unwrap();
        write_record("e");
        guard.commit().unwrap();
        assert!(cfg::env_data_dir(Scope::Local, "e").unwrap().is_dir());
        assert!(!marker_path(Scope::Local, "e").exists());
        assert_eq!(remnant(Scope::Local, "e"), Remnant::None);
    }

    /// An interrupt during `new` fails it at the commit, and the guard
    /// removes the environment, record included.
    #[test]
    fn an_interrupted_new_is_removed_at_its_commit() {
        let (_s, _t) = roots();
        let guard = NewEnvGuard::begin(Scope::Local, "e", None).unwrap();
        write_record("e");
        INTERRUPTED.store(true, Ordering::SeqCst);
        let err = guard.commit().unwrap_err().to_string();
        INTERRUPTED.store(false, Ordering::SeqCst);
        assert!(err.contains("interrupted"), "{err}");
        assert!(gone("e"));
    }

    /// A `new` that died left a marker nobody holds: `ls` lists it, `rm`
    /// removes it, and the next `new` wipes it and starts clean.
    #[test]
    fn a_marked_remnant_is_listed_removed_and_replaced() {
        let (_s, _t) = roots();
        let dead = |name: &str| {
            let id = cfg::new_env_id().unwrap();
            fs::create_dir_all(cfg::env_config_dir(Scope::Local, name)).unwrap();
            fs::create_dir_all(cfg::env_data_dir_of(Scope::Local, &id).join("pixi")).unwrap();
            let marker = Marker { pid: 1, id: id.clone(), engine: None, image: None, volume: None };
            fs::write(marker_path(Scope::Local, name), serde_json::to_string(&marker).unwrap()).unwrap();
            cfg::env_data_dir_of(Scope::Local, &id)
        };
        let a_data = dead("a");
        let b_data = dead("b");
        assert_eq!(remnant(Scope::Local, "a"), Remnant::Incomplete);
        let listed: Vec<String> = list_remnants(Scope::Local).into_iter().map(|(n, _)| n).collect();
        assert_eq!(listed, vec!["a".to_string(), "b".to_string()]);
        remove_remnant(Scope::Local, "a").unwrap();
        assert!(!cfg::env_config_dir(Scope::Local, "a").exists() && !a_data.exists());
        let guard = NewEnvGuard::begin(Scope::Local, "b", None).unwrap();
        assert!(!b_data.exists());
        drop(guard);
        assert!(gone("b"));
    }

    /// A marker whose lock is held belongs to a `new` still running: nothing
    /// touches it.
    #[test]
    fn a_remnant_whose_lock_is_held_is_left_alone() {
        let (_s, _t) = roots();
        let held = NewEnvGuard::begin(Scope::Local, "e", None).unwrap();
        fs::create_dir_all(cfg::env_data_dir(Scope::Local, "e").unwrap()).unwrap();
        assert_eq!(remnant(Scope::Local, "e"), Remnant::Busy);
        assert!(remove_remnant(Scope::Local, "e").is_err());
        assert!(NewEnvGuard::begin(Scope::Local, "e", None).is_err());
        assert!(cfg::env_data_dir(Scope::Local, "e").unwrap().is_dir());
        assert!(marker_path(Scope::Local, "e").is_file());
        drop(held);
    }

    /// Files with no marker come from an older mim: `new` refuses and names
    /// `mim rm`, which removes them.
    #[test]
    fn an_unmarked_remnant_is_refused_by_new_and_removed_by_rm() {
        let (_s, _t) = roots();
        fs::create_dir_all(cfg::env_config_dir(Scope::Local, "e")).unwrap();
        fs::write(cfg::env_config_dir(Scope::Local, "e").join("env.flags.yaml"), "x").unwrap();
        assert_eq!(remnant(Scope::Local, "e"), Remnant::Unmarked);
        let err = NewEnvGuard::begin(Scope::Local, "e", None).err().unwrap().to_string();
        assert!(err.contains("mim rm e"), "{err}");
        remove_remnant(Scope::Local, "e").unwrap();
        assert!(gone("e"));
    }

    /// ENV-2: a recorded environment is never a remnant: `new` refuses it, so
    /// a failing second `new` cannot delete it, and `rm` of a remnant spares
    /// it even with a stray marker.
    #[test]
    fn a_recorded_environment_is_never_cleaned_as_a_remnant() {
        let (_s, _t) = roots();
        write_record("e");
        crate::test_fixtures::give_id(Scope::Local, "e");
        fs::create_dir_all(cfg::env_data_dir(Scope::Local, "e").unwrap()).unwrap();
        let err = NewEnvGuard::begin(Scope::Local, "e", None).err().unwrap().to_string();
        assert!(err.contains("already exists"), "{err}");
        fs::write(marker_path(Scope::Local, "e"), "{}").unwrap();
        assert!(remove_remnant(Scope::Local, "e").is_err());
        assert!(has_record(Scope::Local, "e"));
        assert!(cfg::env_data_dir(Scope::Local, "e").unwrap().is_dir());
    }

    /// A container `new` records the image tag and prefix volume it will
    /// create, and a remnant's removal names both.
    #[test]
    fn a_container_remnant_names_its_image_and_volume() {
        let (_s, _t) = roots();
        let guard = NewEnvGuard::begin(Scope::Local, "e", Some(ContainerEngine::Podman)).unwrap();
        let marker: Marker =
            serde_json::from_str(&fs::read_to_string(marker_path(Scope::Local, "e")).unwrap()).unwrap();
        let tag = crate::environment::env_image_tag(Scope::Local, &cfg::env_id(Scope::Local, "e").unwrap());
        let volume = crate::paths::prefix_volume(&cfg::env_data_dir(Scope::Local, "e").unwrap());
        assert_eq!(
            engine_objects(Some(&marker)),
            vec![
                (ContainerEngine::Podman, "image", tag),
                (ContainerEngine::Podman, "volume", volume),
            ]
        );
        let apptainer = Marker { engine: Some(ContainerEngine::Apptainer), ..marker.clone() };
        assert!(engine_objects(Some(&apptainer)).is_empty());
        drop(guard);
    }

}
