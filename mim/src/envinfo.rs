//! What `mim info` reports: the host's configuration and environments, or
//! one environment in detail, gathered as data for the command line to
//! render.

use std::collections::BTreeMap;
use std::path::Path;

use crate::config as cfg;
use crate::environment;
use crate::envstore;
use crate::error::{ManagerError, Result};
use crate::inputs::deposited_snapshot_names;
use crate::pixi;
use crate::provision;
use crate::runner::native::{locate_pixi, native_exports};
use crate::selinux::{detect_selinux, SELinuxMode};
use crate::types::*;
use crate::{arch, dotfiles};

/// One environment, as `info <env>` reports it. Serialized, it is the JSON
/// report; `facts` holds what only the text shows.
#[derive(serde::Serialize)]
pub(crate) struct EnvReport {
    pub name: String,
    pub scope: String,
    pub is_default: bool,
    pub backend: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arch: Option<arch::Arch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub morloc_version: Option<Version>,
    /// For a dev env `morloc_version` is the stdlib base; the developer
    /// builds the compiler from this source tree.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dev: Option<Source>,
    /// For a local-runtime env `morloc_version` is the adopted binary's
    /// `x.y.z-local`; the runtime dir is here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_runtime: Option<Source>,
    pub materialized: bool,
    pub folders: Folders,
    /// In the order the launch sets them; JSON sorts them by name.
    #[serde(serialize_with = "sorted_map")]
    pub environment: Vec<(String, String)>,
    pub dependencies: Deps,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cert_bundle: Option<CertInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dotfiles: Option<DotfilesInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<Container>,
    #[serde(skip)]
    pub facts: TextFacts,
}

fn sorted_map<S: serde::Serializer>(pairs: &[(String, String)], s: S) -> std::result::Result<S::Ok, S::Error> {
    serde::Serialize::serialize(&pairs.iter().cloned().collect::<BTreeMap<_, _>>(), s)
}

#[derive(serde::Serialize)]
pub(crate) struct Source {
    pub source: String,
}

/// Host paths. Natively the runtime shares the data dir; a container
/// stages it under `runtime/`.
#[derive(serde::Serialize)]
pub(crate) struct Folders {
    pub data_dir: String,
    pub runtime: String,
    pub pixi: String,
    pub requirements: String,
    pub cache: String,
    /// The effective shell home of a docker/podman env.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    /// Set only when `home` is a host directory bind-mounted as $HOME,
    /// which `rm` never deletes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mount_home: Option<String>,
    pub config: String,
}

/// `languages`, `installed` and `pinned` are the morloc-declared intent;
/// `packages` is the solved world from pixi.lock.
#[derive(serde::Serialize)]
pub(crate) struct Deps {
    pub languages: Vec<String>,
    /// Languages kept installed even when unused (`--lang`); a solved
    /// language not listed here was provisioned on demand.
    pub pinned: Vec<String>,
    pub installed: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub system_packages: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conda_packages: Vec<String>,
    /// Deposited module-pin files, by the names `modify --no-modules-file`
    /// accepts.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub module_pins: Vec<String>,
    pub packages: Vec<pixi::LockedPackage>,
}

/// The CA bundle the env trusts: its host source, which mim reads and never
/// owns, and the fingerprints materialized from it.
#[derive(serde::Serialize)]
pub(crate) struct CertInfo {
    pub source: String,
    pub fingerprints: Vec<String>,
}

/// The dotfiles copied into the env's home: where from, and how many files
/// the copy still accounts for.
#[derive(serde::Serialize)]
pub(crate) struct DotfilesInfo {
    pub source: String,
    pub files: usize,
}

/// Image and recipe detail of a container env.
#[derive(serde::Serialize)]
pub(crate) struct Container {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// The OCI FROM; docker/podman only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_image: Option<String>,
    /// docker/podman only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shm_size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dockerfile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_sif: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layered_sif: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deffile: Option<String>,
    pub flags: FlagConfig,
}

/// A file the env refers to, and whether it is there.
pub(crate) struct Artifact {
    pub path: String,
    pub exists: bool,
}

impl Artifact {
    fn at(path: &Path) -> Artifact {
        Artifact { path: path.display().to_string(), exists: path.exists() }
    }
}

/// What the text report shows beyond the JSON.
#[derive(Default)]
pub(crate) struct TextFacts {
    /// The name the environment is stored under, which commands take.
    pub env_name: String,
    pub engine: Option<ContainerEngine>,
    pub dockerfile: Option<Artifact>,
    pub base_sif: Option<Artifact>,
    pub layered_sif: Option<Artifact>,
    pub deffile: Option<Artifact>,
    /// An apptainer env's Dockerfile, its OCI-fallback recipe.
    pub fallback_dockerfile: Option<Artifact>,
    /// The engine flag file, when there is one, and what it materializes to
    /// for this engine in each phase that has flags.
    pub flag_file: Option<String>,
    pub phase_flags: Vec<(&'static str, Vec<String>)>,
}

/// The env's Dockerfile path to surface in `info`, or None: present when the
/// env records a custom recipe or a requirement-derived build left a
/// documentation copy on disk.
fn info_dockerfile_path(scope: Scope, name: &str, has_custom_recipe: bool) -> Option<std::path::PathBuf> {
    let p = cfg::env_dockerfile_path(scope, name);
    if has_custom_recipe || p.exists() {
        Some(p)
    } else {
        None
    }
}

/// The env-related variables a `run`/`serve` process sees, with the values it
/// sees them as: host paths natively, in-container paths under a container.
pub(crate) fn info_env_exports(
    scope: Scope,
    data_dir: &Path,
    name: &str,
    engine: Option<ContainerEngine>,
) -> Vec<(String, String)> {
    match engine {
        // MORLOC_STATE is not exported natively: the nexus defaults it to
        // MORLOC_HOME.
        None => {
            let runtime = cfg::read_native_runtime(scope, name).unwrap_or(NativeRuntime {
                activation_env: Vec::new(),
                manager_version: None,
                morloc_bin: None,
                fhs_wrapper: None,
                stale_capture: false,
            });
            // Without an agent `run` refuses to launch, so nothing is exported.
            match provision::mim_agent_for_host(scope) {
                Ok(hook) => native_exports(name, data_dir, &runtime, &hook, locate_pixi(scope).as_deref()),
                Err(_) => Vec::new(),
            }
        }
        Some(e) => crate::runner::launch::run_env(e, "<host $HOME>"),
    }
}

/// The languages the environment provisions -- the union across the installed
/// baseline (per-program specs plus the `--lang` toolchain pins), one entry per
/// language with its version constraint when one is pinned.
fn info_languages(ctx: &envstore::EnvContext) -> Vec<String> {
    let specs = ctx.gather_installed().unwrap_or_default();
    let mut by_lang: BTreeMap<String, Option<String>> = BTreeMap::new();
    for spec in &specs {
        for l in &spec.languages {
            let entry = by_lang.entry(l.lang.clone()).or_insert(None);
            if entry.is_none() {
                if let Some(c) = l.constraint.as_deref().filter(|c| *c != "*") {
                    *entry = Some(c.to_string());
                }
            }
        }
    }
    by_lang
        .into_iter()
        .map(|(lang, c)| match c {
            Some(c) => format!("{lang}@{c}"),
            None => lang,
        })
        .collect()
}

/// Language-runtime versions found in the solved world, e.g. `["python
/// 3.12.4 (pinned)", "rust 1.83.0 (on demand)"]`: pinned is a `--lang`
/// baseline language, on demand one a built module brought in. The
/// runtime-package -> language map is shared with `doctor`.
pub(crate) fn info_runtimes(locked: &[pixi::LockedPackage], pinned: &[String]) -> Vec<String> {
    // `--lang` pins store the short code `py`; the solved runtime reports `python`.
    let is_pinned = |lang: &str| pinned.iter().any(|p| p == lang || (p == "py" && lang == "python"));
    pixi::runtime_languages(locked)
        .into_iter()
        .map(|(lang, ver)| {
            let tag = if is_pinned(lang) { "pinned" } else { "on demand" };
            format!("{lang} {ver} ({tag})")
        })
        .collect()
}

/// The scope of `name` that `info` reports on: the system scope's with
/// `system`, else the one `name` resolves to.
pub(crate) fn report_scope(name: &str, system: bool) -> Result<Scope> {
    if !system {
        return cfg::find_env_scope(name);
    }
    if !cfg::env_config_path(Scope::System, name).is_file() {
        return Err(ManagerError::EnvironmentNotFound(format!("{name} (in system scope)")));
    }
    Ok(Scope::System)
}

/// Gather what `info` reports about environment `env_name` of `scope`.
pub(crate) fn env_report(scope: Scope, env_name: &str) -> Result<EnvReport> {
    let ec = cfg::read_env_config(scope, env_name)?;
    let data_dir = cfg::env_data_dir(scope, env_name);
    let engine = ec.backend.container_engine();
    let is_oci = matches!(engine, Some(e) if e.is_oci());
    let dep_ctx = envstore::EnvContext::new(&data_dir);
    let runtime = match engine {
        Some(_) => data_dir.join("runtime"),
        None => data_dir.clone(),
    };
    // A native env writes a runtime record when provisioned; a container env
    // has a built image.
    let materialized = match engine {
        None => cfg::read_native_runtime(scope, env_name).is_ok(),
        Some(_) => ec.built_image.is_some(),
    };
    let platform = morloc_deps::platform::conda_platform();
    let flags = cfg::read_flag_config(scope, env_name).unwrap_or_default();
    let dockerfile = info_dockerfile_path(scope, env_name, ec.dockerfile.is_some());
    let deffile = ec.singularity_def.as_ref().map(|_| cfg::env_deffile_path(scope, env_name));
    let apptainer = engine == Some(ContainerEngine::Apptainer);
    let sif = |p: &Option<String>| if apptainer { p.clone() } else { None };
    let flag_path = cfg::env_flags_yaml_path(scope, env_name);
    let flag_file = (engine.is_some() && flag_path.is_file()).then(|| flag_path.display().to_string());
    let phase_flags = match (engine, &flag_file) {
        (Some(e), Some(_)) => [("build", Phase::Build), ("run", Phase::Run), ("start", Phase::Start)]
            .into_iter()
            .map(|(label, phase)| (label, flags.materialize(phase, e)))
            .filter(|(_, f)| !f.is_empty())
            .collect(),
        _ => Vec::new(),
    };
    let facts = TextFacts {
        env_name: env_name.to_string(),
        engine,
        dockerfile: dockerfile.as_deref().map(Artifact::at),
        base_sif: sif(&ec.base_sif).map(|p| Artifact::at(Path::new(&p))),
        layered_sif: sif(&ec.layered_sif).map(|p| Artifact::at(Path::new(&p))),
        deffile: deffile.as_deref().map(Artifact::at),
        fallback_dockerfile: (apptainer && ec.dockerfile.is_some())
            .then(|| Artifact::at(&cfg::env_dockerfile_path(scope, env_name))),
        flag_file,
        phase_flags,
    };
    let container = engine.map(|e| Container {
        image: ec.built_image.clone(),
        base_image: e.is_oci().then(|| ec.base_image.clone()),
        shm_size: e.is_oci().then(|| ec.shm_size.clone()),
        dockerfile: dockerfile.as_ref().map(|p| p.display().to_string()),
        base_sif: sif(&ec.base_sif),
        layered_sif: sif(&ec.layered_sif),
        deffile: deffile.as_ref().map(|p| p.display().to_string()),
        flags,
    });
    Ok(EnvReport {
        name: ec.name.clone(),
        scope: match scope {
            Scope::Local => "local",
            Scope::System => "system",
        }
        .to_string(),
        is_default: environment::effective_default() == Some((env_name.to_string(), scope)),
        backend: ec.backend.label().to_string(),
        arch: ec.oci_arch().ok().flatten(),
        morloc_version: ec.morloc_version.clone(),
        dev: ec.dev.as_ref().map(|d| Source { source: d.source.clone() }),
        local_runtime: ec.local_runtime.as_ref().map(|l| Source { source: l.source.clone() }),
        materialized,
        folders: Folders {
            data_dir: data_dir.display().to_string(),
            runtime: runtime.display().to_string(),
            pixi: dep_ctx.pixi_dir().display().to_string(),
            requirements: dep_ctx.requirements_dir().display().to_string(),
            cache: data_dir.join("cache").display().to_string(),
            // A configured host mount shadows the env-owned `<data_dir>/home`.
            home: is_oci.then(|| cfg::effective_env_home(&ec, &data_dir).display().to_string()),
            mount_home: ec.mount_home.clone(),
            config: cfg::env_config_path(scope, env_name).display().to_string(),
        },
        environment: info_env_exports(scope, &data_dir, env_name, engine),
        dependencies: Deps {
            languages: info_languages(&dep_ctx),
            pinned: dep_ctx.pinned_languages().unwrap_or_default(),
            installed: dep_ctx.installed_program_names().unwrap_or_default(),
            system_packages: ec.system_packages.clone(),
            conda_packages: ec.conda_packages.clone(),
            module_pins: deposited_snapshot_names(&data_dir),
            packages: pixi::locked_packages(&dep_ctx.pixi_dir(), &platform).unwrap_or_default(),
        },
        cert_bundle: ec.cert_bundle.as_ref().map(|src| CertInfo {
            source: src.clone(),
            fingerprints: ec.cert_fingerprints.clone(),
        }),
        dotfiles: dotfiles::read_manifest(&data_dir).map(|m| DotfilesInfo { source: m.source, files: m.files.len() }),
        container,
        facts,
    })
}

/// The host, as `info` with no environment reports it.
#[derive(serde::Serialize)]
pub(crate) struct Overview {
    pub default: String,
    pub local_engine: String,
    pub system_engine: String,
    pub selinux: String,
    pub directories: BTreeMap<String, DirInfo>,
    pub local: Vec<environment::EnvInfo>,
    pub system: Vec<environment::EnvInfo>,
}

#[derive(serde::Serialize)]
pub(crate) struct DirInfo {
    pub path: String,
    pub exists: bool,
}

/// The overview's directories, by key, with the label the text shows.
pub(crate) const OVERVIEW_DIRS: [(&str, &str); 4] = [
    ("config_local", "Config (local)"),
    ("data_local", "Data (local)"),
    ("config_system", "Config (system)"),
    ("data_system", "Data (system)"),
];

/// Gather what `info` reports about the host.
pub(crate) fn overview() -> Overview {
    let engine = |scope| {
        cfg::read_config::<Config>(&cfg::config_path(scope))
            .map(|c| c.backend.label().to_string())
            .unwrap_or_else(|_| "unset".to_string())
    };
    let directories = OVERVIEW_DIRS
        .iter()
        .zip([
            cfg::config_dir(Scope::Local),
            cfg::data_dir(Scope::Local),
            cfg::config_dir(Scope::System),
            cfg::data_dir(Scope::System),
        ])
        .map(|((key, _), path)| {
            (key.to_string(), DirInfo { path: path.display().to_string(), exists: path.is_dir() })
        })
        .collect();
    let envs = |scope| environment::list_environments(scope, environment::default_in(scope).as_deref());
    Overview {
        default: environment::resolve_default_environment()
            .map(|(name, _, _)| name)
            .unwrap_or_else(|_| "none".to_string()),
        local_engine: engine(Scope::Local),
        system_engine: engine(Scope::System),
        selinux: match detect_selinux() {
            SELinuxMode::Enforcing => "enforcing",
            SELinuxMode::Permissive => "permissive",
            SELinuxMode::Disabled => "not detected",
        }
        .to_string(),
        directories,
        local: envs(Scope::Local),
        system: envs(Scope::System),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info_runtimes_tags_pinned_vs_on_demand() {
        let locked = vec![
            pixi::LockedPackage { name: "python".to_string(), version: "3.12.4".to_string(), kind: "conda".to_string() },
            pixi::LockedPackage { name: "rust".to_string(), version: "1.83.0".to_string(), kind: "conda".to_string() },
        ];
        // `py` is pinned (note the short-code -> `python` runtime normalization);
        // rust is present but unpinned, so it reads as on-demand.
        let out = info_runtimes(&locked, &["py".to_string()]);
        assert_eq!(out, vec!["python 3.12.4 (pinned)".to_string(), "rust 1.83.0 (on demand)".to_string()]);
    }

    /// `info` lists every managed-env variable a native run exports.
    #[test]
    fn info_lists_the_native_runners_managed_exports() {
        let tmp = tempfile::tempdir().unwrap();
        cfg::test_roots::set(tmp.path());
        let keys: Vec<String> =
            info_env_exports(Scope::Local, tmp.path(), "n", None).into_iter().map(|(k, _)| k).collect();
        for k in [
            crate::envvars::HOME,
            crate::envvars::ENV,
            crate::envvars::BUILD_HOOK,
            crate::envvars::BIN,
            crate::envvars::STRICT_CONDA,
        ] {
            assert!(keys.iter().any(|x| x == k), "{k} missing from {keys:?}");
        }
    }
}
