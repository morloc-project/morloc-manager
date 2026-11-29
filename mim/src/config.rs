use std::fs;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

use crate::error::{ManagerError, Result};
use crate::types::*;

// ======================================================================
// Path utilities
// ======================================================================

/// The per-environment home directory on the host: `<data_dir>/home`. Bind-
/// mounted as the container `$HOME` under docker/podman, so dotfiles dropped
/// here (.bashrc, .vimrc, nested .config/...) apply inside the env's shells.
pub fn env_home_dir(data_dir: impl AsRef<Path>) -> PathBuf {
    data_dir.as_ref().join("home")
}

/// The environment's morloc runtime prefix (MORLOC_HOME) as the HOST sees it.
///
/// A native environment is materialized flat: its data dir is both the runtime
/// prefix and the mutable state, so `morloc init` writes `bin/` and `lib/`
/// straight into it. A container environment separates the two, because they
/// mount at different places inside the container, and the runtime lives one
/// level down under `runtime/`. Anything looking for the nexus, a shared
/// library, or an installed program's launcher has to know which shape it is
/// looking at -- a check written for the flat layout reports every program in
/// every container environment as missing.
pub fn env_runtime_dir(ec: &EnvironmentConfig, data_dir: impl AsRef<Path>) -> PathBuf {
    let data_dir = data_dir.as_ref();
    if ec.backend.is_native() {
        data_dir.to_path_buf()
    } else {
        data_dir.join("runtime")
    }
}

/// The launcher an installed program is invoked through, as the HOST sees it.
/// `morloc make --install` writes it into the runtime prefix's `bin/`.
pub fn env_program_launcher(
    ec: &EnvironmentConfig,
    data_dir: impl AsRef<Path>,
    program: &str,
) -> PathBuf {
    env_runtime_dir(ec, data_dir).join("bin").join(program)
}

/// The host directory that actually backs the environment's `$HOME`: the
/// configured `mount_home` when the env has one (it shadows the env-owned home
/// at run time), else `<data_dir>/home`. The single answer for every site that
/// reports or reasons about "the env's home on the host".
pub fn effective_env_home(ec: &EnvironmentConfig, data_dir: impl AsRef<Path>) -> PathBuf {
    match &ec.mount_home {
        Some(p) => PathBuf::from(p),
        None => env_home_dir(data_dir),
    }
}

/// Create `<data_dir>/home` if absent and return it. Best-effort: a failure to
/// create (an unwritable data dir) surfaces loudly downstream. Idempotent, so
/// it doubles as the seed point that the run-time paths share.
pub fn ensure_env_home(data_dir: impl AsRef<Path>) -> PathBuf {
    let home = env_home_dir(data_dir);
    let _ = fs::create_dir_all(&home);
    home
}

/// True when any component of the path contains whitespace.
pub fn path_has_whitespace(path: impl AsRef<Path>) -> bool {
    path.as_ref()
        .as_os_str()
        .to_string_lossy()
        .chars()
        .any(char::is_whitespace)
}

/// Pick the user-level base for one of mim's trees: an explicit absolute `xdg`
/// override, else the platform's own answer, else `<home>/<rel>`.
///
/// The platform answer is skipped when it contains whitespace. macOS names it
/// `~/Library/Application Support`, and the native toolchain is a conda prefix
/// under the data dir: conda's compiler activation exports an unquoted
/// `-isystem <prefix>/include` in CFLAGS/CXXFLAGS, which cc-rs, autoconf and
/// setuptools all word-split, so a prefix with a space is torn in half and no
/// native build can link or compile. The XDG layout is space-free on every
/// platform, so mim uses it everywhere.
fn user_base(
    xdg: Option<String>,
    conventional: Option<PathBuf>,
    home: Option<PathBuf>,
    rel: &str,
) -> PathBuf {
    if let Some(p) = xdg.map(PathBuf::from).filter(|p| p.is_absolute()) {
        return p;
    }
    if let Some(p) = conventional.filter(|p| !path_has_whitespace(p)) {
        return p;
    }
    home.unwrap_or_else(|| PathBuf::from("~")).join(rel)
}

/// Refuse a native environment root whose path contains whitespace. Conda's
/// compiler activation writes this path into CFLAGS/CXXFLAGS unquoted and the
/// build tools that read them split on whitespace, so nothing native can be
/// built under such a root; there is no quoting fix on mim's side because the
/// flags are composed by conda. Fail here with the reason rather than a
/// thousand lines of `no such file or directory` from cc-rs.
pub fn reject_whitespace_root(dir: &Path) -> Result<()> {
    if !path_has_whitespace(dir) {
        return Ok(());
    }
    Err(ManagerError::EnvError(format!(
        "the native environment root contains whitespace:\n  {}\n\
         Conda's compiler activation puts this path into CFLAGS/CXXFLAGS \
         unquoted, and cargo, autoconf and setuptools all split those on \
         whitespace, so no native build can succeed here.\n\
         Set XDG_DATA_HOME and XDG_CONFIG_HOME to whitespace-free directories \
         and re-run, or use the container backend.",
        dir.display()
    )))
}

/// Test-only replacement for the four scope roots, per thread so parallel tests
/// cannot see each other's trees. Set with [`test_roots::set`].
#[cfg(test)]
pub mod test_roots {
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        static ROOT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    }

    /// Root every scope under `base`: `<base>/{local,system}/{config,data}`.
    pub fn set(base: &Path) {
        ROOT.with(|r| *r.borrow_mut() = Some(base.to_path_buf()));
    }

    /// The scope root of a test: under its own `set` base, else under a
    /// directory that does not exist, so a test that forgot to set one fails
    /// rather than reading or writing the user's own trees.
    pub(super) fn get(scope: Scope, kind: &str) -> Option<PathBuf> {
        let tag = match scope { Scope::Local => "local", Scope::System => "system" };
        let base = ROOT.with(|r| r.borrow().clone()).unwrap_or_else(|| PathBuf::from("/nonexistent/mim-test-roots"));
        Some(base.join(tag).join(kind))
    }
}

pub fn config_dir(scope: Scope) -> PathBuf {
    #[cfg(test)]
    if let Some(p) = test_roots::get(scope, "config") {
        return p;
    }
    match scope {
        Scope::Local => user_base(
            std::env::var("XDG_CONFIG_HOME").ok(),
            dirs::config_dir(),
            dirs::home_dir(),
            ".config",
        )
        .join("morloc"),
        Scope::System => PathBuf::from("/etc/morloc"),
    }
}

/// Whether this process can create files in `dir`, creating `dir` first when
/// it is missing. Probes by writing, so it answers for the effective user with
/// every ACL and mount option applied, which permission bits alone do not.
pub fn dir_writable(dir: &Path) -> bool {
    if !dir.exists() {
        return fs::create_dir_all(dir).is_ok();
    }
    let probe = dir.join(".write-check");
    match fs::write(&probe, b"") {
        Ok(()) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

pub fn config_path(scope: Scope) -> PathBuf {
    config_dir(scope).join("config.json")
}

pub fn data_dir(scope: Scope) -> PathBuf {
    #[cfg(test)]
    if let Some(p) = test_roots::get(scope, "data") {
        return p;
    }
    match scope {
        Scope::Local => user_base(
            std::env::var("XDG_DATA_HOME").ok(),
            dirs::data_dir(),
            dirs::home_dir(),
            ".local/share",
        )
        .join("morloc"),
        Scope::System => PathBuf::from("/usr/local/share/morloc"),
    }
}

// Environment paths

/// The caller's own `$HOME` for runs in system environment `name`, which they
/// may use but not write.
pub fn system_env_user_home(name: &str) -> Result<PathBuf> {
    Ok(data_dir(Scope::Local).join("system-homes").join(env_id(Scope::System, name)?))
}

pub fn env_config_dir(scope: Scope, name: &str) -> PathBuf {
    config_dir(scope).join("environments").join(name)
}

/// Canonical path for the env config file (YAML).
pub fn env_config_path(scope: Scope, name: &str) -> PathBuf {
    env_config_dir(scope, name).join("env.yaml")
}

/// Legacy env config path. Read-only fallback for environments created before
/// the YAML switch; new writes always go to env.yaml.
pub fn env_config_path_legacy_json(scope: Scope, name: &str) -> PathBuf {
    env_config_dir(scope, name).join("env.json")
}

/// Path to an environment's Dockerfile in its config dir. Holds either a custom
/// recipe (legacy/freeze; recorded in `EnvironmentConfig::dockerfile` and read by
/// freeze/doctor) OR a documentation copy of the requirement-derived Dockerfile
/// the build renders -- the latter is written for reproducibility/debugging and
/// surfaced by `mim info`, but is NOT recorded in `dockerfile`, so freeze/doctor
/// (which gate on that field) ignore it. The two uses are mutually exclusive per
/// environment.
pub fn env_dockerfile_path(scope: Scope, name: &str) -> PathBuf {
    env_config_dir(scope, name).join("Dockerfile")
}

/// Path to an environment's Singularity .def recipe (apptainer; read by freeze).
pub fn env_deffile_path(scope: Scope, name: &str) -> PathBuf {
    env_config_dir(scope, name).join("recipe.def")
}



/// Path to the YAML-format container flag config file (canonical).
pub fn env_flags_yaml_path(scope: Scope, name: &str) -> PathBuf {
    env_config_dir(scope, name).join("env.flags.yaml")
}

/// The file holding the id of environment `name`, which keys its data
/// directory and engine objects so that a rename moves only its config
/// directory.
pub fn env_id_path(scope: Scope, name: &str) -> PathBuf {
    env_config_dir(scope, name).join("id")
}

pub fn env_id(scope: Scope, name: &str) -> Result<String> {
    env_id_if_any(scope, name)?.ok_or_else(|| {
        ManagerError::EnvError(format!(
            "environment '{name}' has no id in {}; it was made by an older mim. Remove it with \
             `mim rm {name}` and create it again.",
            env_id_path(scope, name).display()
        ))
    })
}

/// The id of environment `name`, or `None` when it has no id file.
pub fn env_id_if_any(scope: Scope, name: &str) -> Result<Option<String>> {
    let path = env_id_path(scope, name);
    match fs::read_to_string(&path) {
        Ok(id) if valid_env_id(id.trim()) => Ok(Some(id.trim().to_string())),
        Ok(_) => Err(ManagerError::EnvError(format!("{} does not hold an environment id", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ManagerError::EnvError(format!("cannot read {}: {e}", path.display()))),
    }
}

pub(crate) fn write_env_id(scope: Scope, name: &str, id: &str) -> Result<()> {
    write_file_atomic(&env_id_path(scope, name), id.as_bytes())
}

pub(crate) fn valid_env_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The environment of id `id`, as its scope and name. A system scope's
/// default names only a system environment, so `scopes` limits the search.
/// Two environments sharing an id (a copied config directory) are refused.
pub fn find_env_by_id(id: &str, scopes: &[Scope]) -> Result<Option<(Scope, String)>> {
    let mut found = Vec::new();
    for &scope in scopes {
        for name in list_env_names(scope) {
            if env_id_if_any(scope, &name).ok().flatten().as_deref() == Some(id) {
                found.push((scope, name));
            }
        }
    }
    if found.len() > 1 {
        let names: Vec<String> = found.iter().map(|(_, n)| format!("'{n}'")).collect();
        return Err(ManagerError::EnvError(format!(
            "environments {} share the id {id}; one was copied by hand. Remove the copy.",
            names.join(" and ")
        )));
    }
    Ok(found.pop())
}

/// A fresh environment id.
pub(crate) fn new_env_id() -> Result<String> {
    use std::io::Read;
    let mut bytes = [0u8; 8];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| ManagerError::EnvError(format!("cannot read /dev/urandom: {e}")))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

pub fn env_data_dir_of(scope: Scope, id: &str) -> PathBuf {
    data_dir(scope).join("environments").join(id)
}

pub fn env_data_dir(scope: Scope, name: &str) -> Result<PathBuf> {
    Ok(env_data_dir_of(scope, &env_id(scope, name)?))
}

/// Path to an environment's exposure config (which modules are served, and how).
/// Lives beside env.yaml; declarative intent, edited by `view`, realized by
/// `start`. Not mounted into the container.
pub fn env_views_path(scope: Scope, name: &str) -> PathBuf {
    env_config_dir(scope, name).join("views.yaml")
}

/// The name this file had before views were called views. Read when the current
/// one is absent, so an environment declared under the old name keeps working
/// and is migrated on the next write rather than silently losing its set --
/// which would surface as `start` reporting that nothing is served.
fn env_views_path_legacy(scope: Scope, name: &str) -> PathBuf {
    env_config_dir(scope, name).join("expose.yaml")
}




// ======================================================================
// Reading configuration
// ======================================================================

pub fn read_config<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = fs::read(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            ManagerError::ConfigPermissionDenied(path.display().to_string())
        } else {
            ManagerError::ConfigNotFound(path.display().to_string())
        }
    })?;
    serde_json::from_slice(&bytes).map_err(|e| ManagerError::ConfigParseError {
        path: path.display().to_string(),
        msg: e.to_string(),
    })
}

/// Read a YAML config file. Falls back through YAML parse, then JSON parse for
/// the same path. Used by env configs to ease migration from env.json.
fn read_yaml_config<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = fs::read(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            ManagerError::ConfigPermissionDenied(path.display().to_string())
        } else {
            ManagerError::ConfigNotFound(path.display().to_string())
        }
    })?;
    serde_yaml::from_slice(&bytes).map_err(|e| ManagerError::ConfigParseError {
        path: path.display().to_string(),
        msg: e.to_string(),
    })
}

/// The default backend: the user's config's, else the machine-wide one's.
pub fn active_backend() -> Option<Backend> {
    [Scope::Local, Scope::System]
        .into_iter()
        .find_map(|scope| read_config::<Config>(&config_path(scope)).ok().and_then(|c| c.backend))
}

/// The config of `scope` alone, to change one of its settings: empty when it
/// has none, an error when it cannot be read, so that a change never
/// replaces what it could not read.
pub fn read_scope_config(scope: Scope) -> Result<Config> {
    let path = config_path(scope);
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        _ => read_config(&path),
    }
}

/// Read an environment's config. Prefers env.yaml; falls back to legacy
/// env.json for envs created before the YAML switch.
pub fn read_env_config(scope: Scope, name: &str) -> Result<EnvironmentConfig> {
    let yaml_path = env_config_path(scope, name);
    // ENV-1: only a listed name is read, so a name with `/` or `..` never
    // leaves the tree, and an older environment whose name is invalid today
    // stays readable by the name it is listed under.
    if !env_listed(scope, name) {
        return Err(ManagerError::ConfigNotFound(yaml_path.display().to_string()));
    }
    let mut ec: EnvironmentConfig = if yaml_path.is_file() {
        read_yaml_config(&yaml_path)?
    } else {
        let json_path = env_config_path_legacy_json(scope, name);
        if json_path.is_file() {
            read_config(&json_path)?
        } else {
            return Err(ManagerError::ConfigNotFound(yaml_path.display().to_string()));
        }
    };
    ec.name = name.to_string();
    migrate_env_config(ec)
}

/// Bring an environment record up to `CURRENT_ENV_SCHEMA`, or reject it loudly.
/// A record from a newer mim (unknown fields already dropped by
/// serde) is refused rather than half-read; an older record is migrated forward
/// one version at a time.
fn migrate_env_config(mut ec: EnvironmentConfig) -> Result<EnvironmentConfig> {
    if ec.schema_version > CURRENT_ENV_SCHEMA {
        return Err(ManagerError::EnvError(format!(
            "environment '{}' was created by a newer mim (env schema v{}, this build \
             understands up to v{}); upgrade mim to use it",
            ec.name, ec.schema_version, CURRENT_ENV_SCHEMA
        )));
    }
    while ec.schema_version < CURRENT_ENV_SCHEMA {
        match ec.schema_version {
            // v1 -> v2: added the optional `dev` block (defaults to None). Purely
            // additive, so bumping the version is the whole migration.
            1 => ec.schema_version = 2,
            // v2 -> v3: added the optional `cert_bundle` path (defaults to None).
            // Purely additive.
            2 => ec.schema_version = 3,
            // v3 -> v4: added the optional `mount_home` path (defaults to None).
            // Additive on disk, but a v4 record read by a v3 mim would silently
            // drop the mount and run with the env-owned home, so the version is
            // bumped to make that record refuse to load there.
            3 => ec.schema_version = 4,
            // v4 -> v5: added the optional `arch` (defaults to the host's).
            // Additive on disk, but a v5 record read by a v4 mim would rebuild
            // and run the image at the host architecture, silently replacing a
            // cross-architecture image, so the version is bumped to make that
            // record refuse to load there.
            4 => ec.schema_version = 5,
            // v5 -> v6 (PROV-11): the variables mim shares with the compiler and
            // its agent were renamed; every older environment must be rebuilt.
            // A v5 mim refuses a v6 record rather than launching it.
            5 => {
                ec.rebuild_required = Some(
                    "was built by a mim that predates the current environment-variable names, \
                     so its compiler or dependency agent may not see this mim's settings"
                        .to_string(),
                );
                ec.schema_version = 6;
            }
            // v6 -> v7: the data directory and engine objects are keyed by the
            // id beside the record, which takes the name from its directory.
            // A v6 mim refuses a v7 record rather than misreading it.
            6 => ec.schema_version = 7,
            v => {
                return Err(ManagerError::EnvError(format!(
                    "environment '{}' uses env schema v{v} with no migration path to v{}; \
                     recreate it with `mim new`",
                    ec.name, CURRENT_ENV_SCHEMA
                )));
            }
        }
    }
    // `dev` and `local_runtime` are mutually exclusive (a dev env builds its own
    // compiler; a local-runtime env adopts a prebuilt one). The type permits both
    // as independent Options, so guard the invariant here rather than let a
    // hand-edited record be silently resolved as dev-wins downstream.
    if ec.dev.is_some() && ec.local_runtime.is_some() {
        return Err(ManagerError::EnvError(format!(
            "environment '{}' sets both `dev` and `local_runtime`, which are mutually \
             exclusive; recreate it with `mim new`",
            ec.name
        )));
    }
    Ok(ec)
}

// ======================================================================
// Writing configuration
// ======================================================================

pub fn write_config<T: serde::Serialize>(path: &Path, val: &T) -> Result<()> {
    let json = serde_json::to_vec(val).map_err(|e| ManagerError::ConfigParseError {
        path: path.display().to_string(),
        msg: e.to_string(),
    })?;
    write_file_atomic(path, &json)
}

/// Replace `path` with `bytes`, under its lock, by writing a temp file and
/// renaming it over, so that a reader or an interruption sees the old file
/// or the new one, never part of either.
fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir).map_err(|e| ManagerError::ConfigParseError {
        path: path.display().to_string(),
        msg: e.to_string(),
    })?;
    best_effort_chmod(dir, 0o755);

    let lock_path = format!("{}.lock", path.display());
    with_file_lock(&lock_path, || {
        let tmp_path = path.with_extension("tmp");
        fs::write(&tmp_path, bytes).map_err(|e| ManagerError::ConfigParseError {
            path: path.display().to_string(),
            msg: e.to_string(),
        })?;
        fs::rename(&tmp_path, path).map_err(|e| ManagerError::ConfigParseError {
            path: path.display().to_string(),
            msg: e.to_string(),
        })?;
        best_effort_chmod(path, 0o644);
        Ok(())
    })
}

/// Atomically write a YAML config file with locking, mirroring `write_config`.
fn write_yaml_config<T: serde::Serialize>(path: &Path, val: &T) -> Result<()> {
    let yaml = serde_yaml::to_string(val).map_err(|e| ManagerError::ConfigParseError {
        path: path.display().to_string(),
        msg: e.to_string(),
    })?;
    write_file_atomic(path, yaml.as_bytes())
}

/// Write an environment config to env.yaml. If a legacy env.json exists from
/// before the YAML switch, leave it in place as a safety net; future reads
/// prefer the YAML.
pub fn write_env_config(scope: Scope, name: &str, ec: &EnvironmentConfig) -> Result<()> {
    // Every write produces a current-schema record; stamp it here so no caller
    // can persist a stale `schema_version`.
    let mut ec = ec.clone();
    ec.schema_version = CURRENT_ENV_SCHEMA;
    write_yaml_config(&env_config_path(scope, name), &ec)
}

/// Path to an environment's runtime serve-record (what `start` actually
/// launched). Host-side, beside the config; read by `status`, removed by `stop`.
pub fn env_serve_runtime_path(scope: Scope, name: &str) -> PathBuf {
    env_config_dir(scope, name).join("serve-runtime.json")
}

/// Read the runtime serve-record, or `None` if absent/unreadable.
/// SERVE-3: a record that is not one this mim writes names no store, so it
/// is refused, naming what it says it started.
pub fn read_serve_runtime(scope: Scope, name: &str) -> Result<Option<ServeRuntime>> {
    let p = env_serve_runtime_path(scope, name);
    let bytes = match fs::read(&p) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ManagerError::EnvError(format!("cannot read {}: {e}", p.display()))),
    };
    serde_json::from_slice(&bytes).map(Some).map_err(|_| unreadable_serve_record(name, &p, &bytes))
}

fn unreadable_serve_record(env: &str, path: &Path, bytes: &[u8]) -> ManagerError {
    let handle = serde_json::from_slice::<serde_json::Value>(bytes).ok().and_then(|v| v.get("handle").cloned());
    let field = |k: &str| handle.as_ref().and_then(|h| h.get(k)).and_then(|v| v.as_str()).map(str::to_string);
    let stop = match (field("engine"), field("name")) {
        (Some(engine), Some(container)) if engine == "apptainer" => {
            format!(" Its server is apptainer instance {container}; stop it with `apptainer instance stop {container}`.")
        }
        (Some(engine), Some(container)) => {
            format!(" Its server is {engine} container {container}; stop it with `{engine} stop {container}`.")
        }
        _ => match handle.as_ref().and_then(|h| h.get("pgid")).and_then(|v| v.as_u64()) {
            Some(pgid) => format!(" Its server is the process group {pgid}; check it before you stop it."),
            None => String::new(),
        },
    };
    ManagerError::EnvError(format!(
        "the serve record of '{env}' ({}) is not one this mim can read; a record from before mim recorded \
         a server's container store is not, so mim cannot tell whether its server is running.{stop} Then \
         run `mim stop --forget --env {env}` to drop the record.",
        path.display()
    ))
}

/// Whether environment `name` has a serve record, readable or not.
pub fn serve_record_exists(scope: Scope, name: &str) -> bool {
    env_serve_runtime_path(scope, name).is_file()
}

/// Write the runtime serve-record (JSON).
pub fn write_serve_runtime(scope: Scope, name: &str, r: &ServeRuntime) -> Result<()> {
    write_config(&env_serve_runtime_path(scope, name), r)
}

/// Remove the runtime serve-record (best effort; a missing file is fine).
pub fn remove_serve_runtime(scope: Scope, name: &str) {
    let _ = fs::remove_file(env_serve_runtime_path(scope, name));
}

/// Path to a native environment's materialization record (the captured toolchain
/// activation). Host-side, beside the config; written when the native toolchain
/// is provisioned, read by the native Runner.
pub fn env_native_runtime_path(scope: Scope, name: &str) -> PathBuf {
    env_config_dir(scope, name).join("native-runtime.json")
}

/// Read the native materialization record. An absent record means the native
/// environment has not been materialized yet.
pub fn read_native_runtime(scope: Scope, name: &str) -> Result<NativeRuntime> {
    let p = env_native_runtime_path(scope, name);
    if p.is_file() {
        let mut r: NativeRuntime = read_config(&p)?;
        // RUN-6: records are normalized on every read.
        r.stale_capture = morloc_deps::pixi::activated_twice(&r.activation_env);
        morloc_deps::pixi::normalize_activation(&mut r.activation_env);
        Ok(r)
    } else {
        Err(ManagerError::ConfigNotFound(p.display().to_string()))
    }
}

/// Write the native materialization record (JSON).
pub fn write_native_runtime(scope: Scope, name: &str, r: &NativeRuntime) -> Result<()> {
    write_config(&env_native_runtime_path(scope, name), r)
}

/// Path to a native environment's persisted requirement inputs.
pub fn env_inputs_path(scope: Scope, name: &str) -> PathBuf {
    env_config_dir(scope, name).join("env-inputs.json")
}

/// Read the persisted native inputs; an absent file means no `--lang` pins.
pub fn read_env_inputs(scope: Scope, name: &str) -> Result<EnvInputs> {
    let p = env_inputs_path(scope, name);
    match fs::symlink_metadata(&p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(EnvInputs::default()),
        _ => read_config(&p),
    }
}

/// Write the persisted native inputs (JSON).
pub fn write_env_inputs(scope: Scope, name: &str, inputs: &EnvInputs) -> Result<()> {
    write_config(&env_inputs_path(scope, name), inputs)
}

/// Read an environment's views. An absent file means the environment presents
/// no views yet (the default), not an error.
pub fn read_views(scope: Scope, name: &str) -> Result<ViewSet> {
    let path = env_views_path(scope, name);
    if path.is_file() {
        return read_yaml_config(&path);
    }
    let legacy = env_views_path_legacy(scope, name);
    if legacy.is_file() {
        return read_yaml_config(&legacy);
    }
    Ok(ViewSet::default())
}

/// Write an environment's views (atomic, locked), removing the file's former
/// name so the next read has one answer rather than two that can disagree.
pub fn write_views(scope: Scope, name: &str, views: &ViewSet) -> Result<()> {
    write_yaml_config(&env_views_path(scope, name), views)?;
    let _ = fs::remove_file(env_views_path_legacy(scope, name));
    Ok(())
}

// ======================================================================
// Scope utilities
// ======================================================================

/// Find which scope an environment lives in. Checks local first, then system.
pub fn find_env_scope(name: &str) -> Result<Scope> {
    // The name becomes a path component; `..` or `/` would leave the tree.
    crate::environment::validate_env_name(name)?;
    for scope in [Scope::Local, Scope::System] {
        if env_listed(scope, name) {
            return Ok(scope);
        }
    }
    Err(ManagerError::EnvironmentNotFound(name.to_string()))
}

/// Whether `name` is an environment of `scope` under exactly that spelling. A
/// path test alone would let `FOO` find `foo` on a case-folding filesystem,
/// while every engine name derived from `FOO` names nothing.
pub(crate) fn env_listed(scope: Scope, name: &str) -> bool {
    list_env_names(scope).iter().any(|n| n == name)
}

/// List environment names in a given scope. Recognizes both env.yaml (new) and
/// env.json (legacy) so envs created before the YAML switch still appear.
pub fn list_env_names(scope: Scope) -> Vec<String> {
    let env_dir = config_dir(scope).join("environments");
    if !env_dir.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&env_dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            let p = e.path();
            p.join("env.yaml").is_file() || p.join("env.json").is_file()
        })
        .filter_map(|e| e.file_name().into_string().ok())
        .collect()
}


// ======================================================================
// Flag configuration (env.flags.yaml)
// ======================================================================

/// Read an env's container flag configuration from `env.flags.yaml`.
/// Strict schema: unknown sections or engine names are parse errors.
/// Absent file -> `FlagConfig::default()` (all empty).
pub fn read_flag_config(scope: Scope, name: &str) -> Result<FlagConfig> {
    let yaml_path = env_flags_yaml_path(scope, name);
    if !yaml_path.is_file() {
        return Ok(FlagConfig::default());
    }
    read_flag_file(&yaml_path)
}

/// Read a flag file at an explicit path: a user's `--flagfile`, or the
/// environment's own. Same strict schema and shell expansion as
/// [`read_flag_config`]; unlike it, a missing file is an error, since a path
/// the user named should exist.
pub fn read_flag_file(path: &Path) -> Result<FlagConfig> {
    check_flag_config(read_yaml_config(path)?)
}

fn check_flag_config(mut cfg: FlagConfig) -> Result<FlagConfig> {
    expand_flag_config(&mut cfg);
    for section in [&cfg.build, &cfg.run, &cfg.start] {
        for list in [&section.all, &section.docker, &section.podman, &section.apptainer] {
            reject_platform_flag(list)?;
        }
    }
    Ok(cfg)
}

/// `--platform` is owned by the environment's `arch`: as a raw engine flag it
/// would select a base image the pixi lock, the compiler and the mim agent were
/// not built for, or run the built image at the wrong platform. Checked on the
/// flag file's every section and on one-shot `-x` flags alike.
pub fn reject_platform_flag(flags: &[String]) -> Result<()> {
    if flags.iter().any(|a| a == "--platform" || a.starts_with("--platform=")) {
        return Err(ManagerError::EnvError(
            "--platform cannot be passed as an engine flag: the pixi lock, the \
             compiler and the mim agent must all match the image's architecture. \
             Choose it with `mim new --arch <x86_64|arm64>` instead."
                .to_string(),
        ));
    }
    Ok(())
}

/// Make `src` the environment's flag file at `dst`, replacing whatever was
/// there. The file is validated first so a schema error leaves the old one in
/// place, then copied byte for byte: the user wrote it, comments and all, and
/// a re-rendering would lose those.
pub fn install_flag_file(src: &Path, dst: &Path) -> Result<()> {
    // The bytes checked are the bytes installed.
    let bytes = fs::read(src).map_err(|e| ManagerError::ConfigParseError {
        path: src.display().to_string(),
        msg: e.to_string(),
    })?;
    check_flag_config(serde_yaml::from_slice(&bytes).map_err(|e| ManagerError::ConfigParseError {
        path: src.display().to_string(),
        msg: e.to_string(),
    })?)?;
    write_file_atomic(dst, &bytes)
}

/// Remove the environment's flag file. Returns whether there was one.
pub fn remove_flag_config(scope: Scope, name: &str) -> Result<bool> {
    let yaml_path = env_flags_yaml_path(scope, name);
    match fs::remove_file(&yaml_path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(ManagerError::ConfigParseError {
            path: yaml_path.display().to_string(),
            msg: e.to_string(),
        }),
    }
}


fn expand_flag_config(cfg: &mut FlagConfig) {
    expand_engine_flags(&mut cfg.build);
    expand_engine_flags(&mut cfg.run);
    expand_engine_flags(&mut cfg.start);
}

fn expand_engine_flags(ef: &mut EngineFlags) {
    ef.all = expand_list(&ef.all);
    ef.docker = expand_list(&ef.docker);
    ef.podman = expand_list(&ef.podman);
    ef.apptainer = expand_list(&ef.apptainer);
}

fn expand_list(items: &[String]) -> Vec<String> {
    items.iter().flat_map(|s| shell_expand_line(s)).collect()
}

/// Expand a string through the shell, getting glob expansion, environment
/// variable expansion, tilde expansion, and quote handling. Falls back
/// to simple whitespace splitting if the shell invocation fails.
fn shell_expand_line(line: &str) -> Vec<String> {
    let output = StdCommand::new("sh")
        .args(["-c", &format!("printf '%s\\0' {}", line)])
        .output();
    match output {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let tokens: Vec<String> = stdout
                .split('\0')
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect();
            if tokens.is_empty() {
                line.split_whitespace().map(|s| s.to_string()).collect()
            } else {
                tokens
            }
        }
        _ => line.split_whitespace().map(|s| s.to_string()).collect(),
    }
}

// ======================================================================
// File locking
// ======================================================================

fn with_file_lock<F, T>(lock_path: &str, action: F) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    if let Some(parent) = Path::new(lock_path).parent() {
        let _ = fs::create_dir_all(parent);
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o644)
        .open(lock_path)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                ManagerError::ConfigPermissionDenied(format!(
                    "{}. Use sudo for system-scope operations", lock_path
                ))
            } else {
                ManagerError::ConfigParseError {
                    path: lock_path.to_string(),
                    msg: format!("Failed to open lock file: {e}"),
                }
            }
        })?;

    use nix::fcntl::FlockArg;
    let locked = nix::fcntl::Flock::lock(file, FlockArg::LockExclusive).map_err(
        |(_file, errno)| ManagerError::ConfigParseError {
            path: lock_path.to_string(),
            msg: format!("Failed to acquire lock: {errno}"),
        },
    )?;

    let result = action();

    // Lock is released when Flock is dropped
    drop(locked);
    result
}

// ======================================================================
// Internal
// ======================================================================

fn best_effort_chmod(path: &Path, mode: u32) {
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

/// The flag configuration an invocation runs under: the file named with
/// `--flagfile`, or the environment's own env.flags.yaml. A one-shot file
/// replaces the persisted one whole for this invocation, the way `modify
/// --flagfile` replaces it for good.
pub(crate) fn flag_source(scope: Scope, name: &str, flagfile: Option<&str>) -> Result<FlagConfig> {
    match flagfile {
        Some(path) => read_flag_file(std::path::Path::new(path)),
        None => read_flag_config(scope, name),
    }
}

/// Install `flagfile`, if given, as the environment's env.flags.yaml.
pub(crate) fn install_env_flagfile(scope: Scope, name: &str, flagfile: Option<&str>) -> Result<()> {
    if let Some(f) = flagfile {
        install_flag_file(
            std::path::Path::new(f),
            &env_flags_yaml_path(scope, name),
        )?;
        eprintln!("Installed {f} as the engine flag file of '{name}'.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // A minimal env.yaml body omitting `schema_version` (a pre-versioning record).
    const V1_YAML: &str = "name: test\nbase_image: \"img:1\"\nengine: podman\n";

    fn env_with(backend: Backend) -> EnvironmentConfig {
        EnvironmentConfig::new_backend(
            "test".to_string(),
            backend,
            "img:1".to_string(),
            None,
            None,
            Vec::new(),
            Vec::new(),
        )
    }

    #[test]
    fn views_declared_under_the_old_file_name_are_still_read() {
        // Renaming the file must not silently lose a declared set: that would
        // surface as `start` reporting nothing to serve, with the declaration
        // sitting on disk under a name nothing reads any more.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("environments").join("dev");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("expose.yaml"), "mcp:\n- dna\n").unwrap();

        let legacy: ViewSet = read_yaml_config(&dir.join("expose.yaml")).unwrap();
        assert_eq!(legacy.mcp, vec!["dna"]);
        // And the current name wins when both exist, so a migrated environment
        // reads its new file rather than a stale copy of the old one.
        std::fs::write(dir.join("views.yaml"), "mcp:\n- util\n").unwrap();
        let current: ViewSet = read_yaml_config(&dir.join("views.yaml")).unwrap();
        assert_eq!(current.mcp, vec!["util"]);
    }

    #[test]
    fn a_container_environment_keeps_its_runtime_one_level_down() {
        // A launcher check written for the flat native layout reports every
        // program in every container environment as missing, which is what kept
        // `expose add` and `start` from ever working there.
        let data = Path::new("/data/environments/dev");
        let container = env_with(Backend::Container(ContainerEngine::Docker));
        assert_eq!(
            env_program_launcher(&container, data, "dna"),
            Path::new("/data/environments/dev/runtime/bin/dna")
        );

        let native = env_with(Backend::Native);
        assert_eq!(
            env_program_launcher(&native, data, "dna"),
            Path::new("/data/environments/dev/bin/dna")
        );
    }

    #[test]
    fn user_base_skips_a_conventional_dir_with_a_space() {
        // macOS: `dirs::data_dir()` is `~/Library/Application Support`.
        let base = user_base(
            None,
            Some(PathBuf::from("/Users/weena/Library/Application Support")),
            Some(PathBuf::from("/Users/weena")),
            ".local/share",
        );
        assert_eq!(base, PathBuf::from("/Users/weena/.local/share"));
        assert!(!path_has_whitespace(&base));
    }

    #[test]
    fn user_base_keeps_a_space_free_conventional_dir() {
        // Linux: the platform answer is already usable, so it wins.
        let base = user_base(
            None,
            Some(PathBuf::from("/home/weena/.local/share")),
            Some(PathBuf::from("/home/weena")),
            ".local/share",
        );
        assert_eq!(base, PathBuf::from("/home/weena/.local/share"));
    }

    #[test]
    fn user_base_prefers_an_absolute_xdg_override() {
        let base = user_base(
            Some("/data/xdg".to_string()),
            Some(PathBuf::from("/home/weena/.local/share")),
            Some(PathBuf::from("/home/weena")),
            ".local/share",
        );
        assert_eq!(base, PathBuf::from("/data/xdg"));
    }

    #[test]
    fn user_base_ignores_a_relative_xdg_override() {
        // Matches `dirs`: XDG vars are honored only when absolute.
        let base = user_base(
            Some("relative/share".to_string()),
            Some(PathBuf::from("/home/weena/.local/share")),
            Some(PathBuf::from("/home/weena")),
            ".local/share",
        );
        assert_eq!(base, PathBuf::from("/home/weena/.local/share"));
    }

    #[test]
    fn whitespace_env_root_is_rejected_with_the_reason() {
        let err = reject_whitespace_root(Path::new(
            "/Users/weena/Library/Application Support/morloc/environments/latest",
        ))
        .expect_err("a root with a space must be refused");
        let msg = err.to_string();
        assert!(msg.contains("CFLAGS"), "unexpected error: {msg}");
        assert!(msg.contains("Application Support"), "names the path: {msg}");
    }

    #[test]
    fn space_free_env_root_is_accepted() {
        assert!(reject_whitespace_root(Path::new(
            "/Users/weena/.local/share/morloc/environments/latest"
        ))
        .is_ok());
    }

    fn parse(yaml: &str) -> EnvironmentConfig {
        serde_yaml::from_str(yaml).expect("valid env config")
    }

    #[test]
    fn missing_schema_version_defaults_to_v1() {
        let ec = parse(V1_YAML);
        assert_eq!(ec.schema_version, 1);
    }

    #[test]
    fn v1_record_migrates_forward() {
        let ec = parse(V1_YAML);
        let migrated = migrate_env_config(ec).expect("v1 migrates");
        assert_eq!(migrated.schema_version, CURRENT_ENV_SCHEMA);
    }

    #[test]
    fn v3_record_migrates_to_v4_without_a_mounted_home() {
        // The `mount_home` field is additive on disk: a v3 record simply has no
        // host home, and the version bump is the whole migration.
        let mut ec = parse(V1_YAML);
        ec.schema_version = 3;
        let migrated = migrate_env_config(ec).expect("v3 migrates");
        assert_eq!(migrated.schema_version, CURRENT_ENV_SCHEMA);
        assert!(migrated.mount_home.is_none());
    }

    #[test]
    fn v4_record_migrates_to_v5_at_the_host_arch() {
        // The `arch` field is additive on disk: a v4 record has no recorded
        // architecture, which resolves to the host's.
        let mut ec = parse(V1_YAML);
        ec.schema_version = 4;
        let migrated = migrate_env_config(ec).expect("v4 migrates");
        assert_eq!(migrated.schema_version, CURRENT_ENV_SCHEMA);
        assert!(migrated.arch.is_none());
        assert_eq!(migrated.container_arch().unwrap(), crate::arch::Arch::host().unwrap());
    }

    /// PROV-11: a v5 record predates the `_MORLOC_` names and must be rebuilt.
    #[test]
    fn v5_record_migrates_to_v6_marked_for_rebuild() {
        let mut ec = parse(V1_YAML);
        ec.schema_version = 5;
        let migrated = migrate_env_config(ec).expect("v5 migrates");
        assert_eq!(migrated.schema_version, CURRENT_ENV_SCHEMA);
        assert!(migrated.rebuild_required.is_some());
    }

    #[test]
    fn arch_round_trips_through_yaml_in_its_canonical_spelling() {
        let mut ec = parse(V1_YAML);
        ec.arch = Some(crate::arch::Arch::X86_64);
        let text = serde_yaml::to_string(&ec).unwrap();
        assert!(text.contains("arch: x86_64"), "{text}");
        let back = parse(&text);
        assert_eq!(back.arch, Some(crate::arch::Arch::X86_64));
        assert_eq!(back.container_arch().unwrap(), crate::arch::Arch::X86_64);
        // Only the canonical spelling is stored, so only it is read back.
        assert!(serde_yaml::from_str::<EnvironmentConfig>(&text.replace("x86_64", "amd64")).is_err());
        // An env without one writes no key at all.
        let plain = parse(V1_YAML);
        assert!(!serde_yaml::to_string(&plain).unwrap().contains("arch"));
    }

    #[test]
    fn oci_arch_follows_the_record_and_the_engine() {
        let mut ec = parse(V1_YAML);
        ec.backend = Backend::Container(ContainerEngine::Docker);
        ec.arch = Some(crate::arch::Arch::Arm64);
        assert_eq!(ec.oci_arch().unwrap(), Some(crate::arch::Arch::Arm64));
        ec.backend = Backend::Container(ContainerEngine::Podman);
        assert_eq!(ec.oci_arch().unwrap(), Some(crate::arch::Arch::Arm64));
        // Apptainer and native have no --platform.
        ec.backend = Backend::Container(ContainerEngine::Apptainer);
        assert_eq!(ec.oci_arch().unwrap(), None);
        ec.backend = Backend::Native;
        assert_eq!(ec.oci_arch().unwrap(), None);
    }

    #[test]
    fn mounted_home_round_trips_through_yaml() {
        let mut ec = parse(V1_YAML);
        ec.mount_home = Some("/host/homes/dev".to_string());
        let back = parse(&serde_yaml::to_string(&ec).unwrap());
        assert_eq!(back.mount_home.as_deref(), Some("/host/homes/dev"));
        // An env without one writes no key at all.
        let plain = parse(V1_YAML);
        assert!(!serde_yaml::to_string(&plain).unwrap().contains("mount_home"));
    }

    #[test]
    fn effective_home_prefers_the_mounted_one() {
        let mut ec = parse(V1_YAML);
        let data = Path::new("/data/env");
        assert_eq!(effective_env_home(&ec, data), data.join("home"));
        ec.mount_home = Some("/host/homes/dev".to_string());
        assert_eq!(effective_env_home(&ec, data), PathBuf::from("/host/homes/dev"));
    }

    #[test]
    fn future_schema_is_rejected() {
        let mut ec = parse(V1_YAML);
        ec.schema_version = CURRENT_ENV_SCHEMA + 1;
        let err = migrate_env_config(ec).expect_err("future schema must fail");
        let msg = err.to_string();
        assert!(
            msg.contains("newer mim"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn unknown_older_schema_without_migration_is_rejected() {
        // Schema 0 is below the v1 baseline and has no migration arm.
        let mut ec = parse(V1_YAML);
        ec.schema_version = 0;
        let err = migrate_env_config(ec).expect_err("schema 0 has no migration path");
        assert!(err.to_string().contains("no migration path"));
    }

    #[test]
    fn both_dev_and_local_runtime_is_rejected() {
        // The type permits both Options; a record (e.g. hand-edited) that sets
        // both must be refused at read rather than silently resolved downstream.
        let mut ec = parse(V1_YAML);
        ec.dev = Some(crate::types::DevConfig { source: "/src".to_string() });
        ec.local_runtime =
            Some(crate::types::LocalRuntimeConfig { source: "/rt".to_string() });
        let err = migrate_env_config(ec).expect_err("dev + local_runtime must fail");
        assert!(err.to_string().contains("mutually exclusive"), "{err}");
    }

    /// ENV-1: a lookup reads only a listed environment, so a `--system` lookup
    /// of `../x` never reads a record outside the environments tree.
    #[test]
    fn a_lookup_refuses_a_name_that_leaves_the_tree() {
        let tmp = tempfile::tempdir().unwrap();
        test_roots::set(tmp.path());
        let outside = config_dir(Scope::System).join("x");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("env.yaml"), V1_YAML).unwrap();
        assert!(matches!(read_env_config(Scope::System, "../x"), Err(ManagerError::ConfigNotFound(_))));
    }

    /// ENV-1: a lookup finds the name exactly as listed, so a legacy
    /// `env.json` environment is found as well as listed.
    #[test]
    fn a_listed_legacy_environment_is_found() {
        let tmp = tempfile::tempdir().unwrap();
        test_roots::set(tmp.path());
        let dir = env_config_dir(Scope::Local, "old");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("env.json"), "{}").unwrap();
        assert_eq!(list_env_names(Scope::Local), vec!["old".to_string()]);
        assert_eq!(find_env_scope("old").unwrap(), Scope::Local);
        assert!(find_env_scope("OLD").is_err());
    }

    /// An unreadable `env-inputs.json` is an error, not "no pins": treating it
    /// as empty would drop the env's language pins on the next rebuild.
    #[test]
    fn a_corrupt_env_inputs_file_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        test_roots::set(tmp.path());
        let p = env_inputs_path(Scope::Local, "e");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, "{ not json").unwrap();
        assert!(read_env_inputs(Scope::Local, "e").is_err());
        fs::remove_file(&p).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("nowhere"), &p).unwrap();
        assert!(read_env_inputs(Scope::Local, "e").is_err());
        fs::remove_file(&p).unwrap();
        assert!(read_env_inputs(Scope::Local, "e").unwrap().lang_pins.is_empty());
    }

    #[test]
    fn config_json_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cfg = Config {
            default_id: Some("0123456789abcdef".to_string()),
            backend: Some(Backend::Container(ContainerEngine::Docker)),
        };
        write_config(&path, &cfg).unwrap();
        let cfg2: Config = read_config(&path).unwrap();
        assert_eq!(cfg2.default_id.as_deref(), Some("0123456789abcdef"));
        assert_eq!(cfg2.backend, Some(Backend::Container(ContainerEngine::Docker)));
    }

    #[test]
    fn config_read_missing_returns_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nonexistent.json");
        let result = read_config::<Config>(&path);
        assert!(matches!(result, Err(ManagerError::ConfigNotFound(_))));
    }

    #[test]
    fn config_read_invalid_json_returns_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.json");
        fs::write(&path, "not json at all").unwrap();
        let result = read_config::<Config>(&path);
        assert!(matches!(result, Err(ManagerError::ConfigParseError { .. })));
    }

    #[test]
    fn env_config_json_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("env.json");
        let ec = EnvironmentConfig {
            schema_version: crate::types::CURRENT_ENV_SCHEMA,
            name: "test".to_string(),
            base_image: "ghcr.io/morloc-project/morloc/morloc-full:0.67.0".to_string(),
            original_image: None,
            dockerfile: None,
            content_hash: None,
            built_image: None,
            singularity_def: None,
            def_content_hash: None,
            base_sif: None,
            layered_sif: None,
            backend: Backend::Container(ContainerEngine::Podman),
            shm_size: "1g".to_string(),
            morloc_version: Some(Version::new(0, 67, 0)),
            system_packages: Vec::new(),
            conda_packages: Vec::new(),
            dev: None,
            local_runtime: None,
            cert_bundle: None,
            cert_fingerprints: Vec::new(),
            mount_home: None,
            arch: None,
            rebuild_required: None,
        };
        write_config(&path, &ec).unwrap();
        let ec2: EnvironmentConfig = read_config(&path).unwrap();
        assert_eq!(ec2.name, "", "the name is the directory's, not the record's");
        assert_eq!(ec2.shm_size, "1g");
        assert_eq!(ec2.morloc_version, Some(Version::new(0, 67, 0)));
    }

    #[test]
    fn a_flagfile_is_validated_then_copied_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("flags.yaml");
        let dst = dir.path().join("env").join("env.flags.yaml");
        let text = "# keep the GPU\nrun:\n  apptainer:\n    - --nv\n";
        std::fs::write(&src, text).unwrap();
        install_flag_file(&src, &dst).unwrap();
        // The bytes travel unchanged, comments included: the file is the
        // user's, not a rendering of it.
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), text);
        assert_eq!(
            read_flag_file(&dst).unwrap().materialize(Phase::Run, ContainerEngine::Apptainer),
            vec!["--nv"]
        );
    }

    #[test]
    fn a_flagfile_that_breaks_the_schema_is_refused_before_anything_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("flags.yaml");
        let dst = dir.path().join("env.flags.yaml");
        std::fs::write(&src, "runn:\n  podman:\n    - --nv\n").unwrap();
        let err = install_flag_file(&src, &dst).unwrap_err().to_string();
        assert!(err.contains("runn"), "got: {err}");
        assert!(!dst.exists());
        // A missing source is an error naming the path, not an empty config.
        let err = read_flag_file(&dir.path().join("nope.yaml")).unwrap_err().to_string();
        assert!(err.contains("nope.yaml"), "got: {err}");
    }

    #[test]
    fn env_config_yaml_round_trip_with_apptainer_fields() {
        let dir = tempfile::tempdir().unwrap();
        // Use a temp env dir layout. write_env_config takes (scope, name) and
        // pins to env_config_path; we use the lower-level write helper
        // to keep the test hermetic.
        let path = dir.path().join("env.yaml");
        let ec = EnvironmentConfig {
            schema_version: crate::types::CURRENT_ENV_SCHEMA,
            name: "dnd".to_string(),
            base_image: "ghcr.io/morloc-project/morloc/morloc-full:0.85.0".to_string(),
            original_image: None,
            dockerfile: None,
            content_hash: None,
            built_image: None,
            singularity_def: Some("recipe.def".to_string()),
            def_content_hash: Some("deadbeef".to_string()),
            base_sif: Some("/data/dnd/sif/base.sif".to_string()),
            layered_sif: Some("/data/dnd/sif/layered.sif".to_string()),
            backend: Backend::Container(ContainerEngine::Apptainer),
            shm_size: "512m".to_string(),
            morloc_version: Some(Version::new(0, 85, 0)),
            system_packages: Vec::new(),
            conda_packages: Vec::new(),
            dev: None,
            local_runtime: None,
            cert_bundle: None,
            cert_fingerprints: Vec::new(),
            mount_home: None,
            arch: None,
            rebuild_required: None,
        };
        let yaml = serde_yaml::to_string(&ec).unwrap();
        std::fs::write(&path, yaml).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        let ec2: EnvironmentConfig = serde_yaml::from_str(&raw).unwrap();
        assert_eq!(ec2.engine().unwrap(), ContainerEngine::Apptainer);
        assert_eq!(ec2.singularity_def.as_deref(), Some("recipe.def"));
        assert_eq!(ec2.base_sif.as_deref(), Some("/data/dnd/sif/base.sif"));
        assert_eq!(ec2.layered_sif.as_deref(), Some("/data/dnd/sif/layered.sif"));
        assert_eq!(ec2.def_content_hash.as_deref(), Some("deadbeef"));
    }

    #[test]
    fn env_config_json_back_compat_reads_without_apptainer_fields() {
        // Legacy env.json (created before the new fields were added) must
        // still deserialize. Use the existing JSON read path.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("env.json");
        let legacy = r#"{
            "name": "legacy",
            "base_image": "ghcr.io/morloc-project/morloc/morloc-full:0.67.0",
            "engine": "podman",
            "shm_size": "512m"
        }"#;
        std::fs::write(&path, legacy).unwrap();
        let ec: EnvironmentConfig = read_config(&path).unwrap();
        assert_eq!(ec.engine().unwrap(), ContainerEngine::Podman);
        assert!(ec.singularity_def.is_none());
        assert!(ec.base_sif.is_none());
        assert!(ec.layered_sif.is_none());
    }

    /// A record written before toolchain paths were pinned gets them on read,
    /// so an existing environment is fixed without a re-solve.
    #[test]
    fn a_recorded_bare_compiler_is_pinned_on_read() {
        let tmp = tempfile::tempdir().unwrap();
        test_roots::set(tmp.path());
        let prefix = tmp.path().join("prefix");
        std::fs::create_dir_all(prefix.join("bin")).unwrap();
        std::fs::write(prefix.join("bin/arm64-apple-darwin20.0.0-clang"), "").unwrap();
        let p = prefix.display().to_string();
        let rt = NativeRuntime {
            activation_env: vec![
                ("CONDA_PREFIX".to_string(), p.clone()),
                ("CC".to_string(), "arm64-apple-darwin20.0.0-clang".to_string()),
                ("CONDA_SHLVL".to_string(), "1".to_string()),
                ("CONDA_BACKUP_CC".to_string(), "arm64-apple-darwin20.0.0-clang".to_string()),
            ],
            manager_version: None,
            morloc_bin: None,
            fhs_wrapper: None,
            stale_capture: false,
        };
        write_native_runtime(Scope::Local, "n", &rt).unwrap();
        let read = read_native_runtime(Scope::Local, "n").unwrap();
        assert!(
            read.activation_env
                .contains(&("CC".to_string(), format!("{p}/bin/arm64-apple-darwin20.0.0-clang"))),
            "{:?}",
            read.activation_env
        );
        assert!(read.stale_capture, "a backup equal to its variable's value marks a double activation");
        assert!(
            !read.activation_env.iter().any(|(k, _)| k == "CONDA_SHLVL" || k.starts_with("CONDA_BACKUP_")),
            "{:?}",
            read.activation_env
        );
    }

    /// A flag file is installed whole or not at all: the file in place is
    /// replaced, never rewritten, and an invalid one leaves it as it was.
    #[test]
    fn a_flag_file_is_installed_whole_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("env/env.flags.yaml");
        let src = dir.path().join("new.yaml");
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::write(&dst, "run:\n  all: [--old]\n").unwrap();
        let held = dir.path().join("held");
        fs::hard_link(&dst, &held).unwrap();
        fs::write(&src, "run:\n  all: [--new]\n").unwrap();
        install_flag_file(&src, &dst).unwrap();
        assert_eq!(fs::read_to_string(&dst).unwrap(), "run:\n  all: [--new]\n");
        assert_eq!(fs::read_to_string(&held).unwrap(), "run:\n  all: [--old]\n", "replaced, not rewritten");
        fs::write(&src, "run:\n  all: [--platform=linux/arm64]\n").unwrap();
        assert!(install_flag_file(&src, &dst).is_err());
        assert_eq!(fs::read_to_string(&dst).unwrap(), "run:\n  all: [--new]\n");
    }
}
