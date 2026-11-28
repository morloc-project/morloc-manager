//! What `mim info` reports about an environment.

use crate::config as cfg;
use crate::envagent;
use crate::environment;
use crate::envstore;
use crate::paths;
use crate::pixi;
use crate::provision;
use crate::runner::native::{locate_pixi, managed_env_vars};
use crate::types::{*};
use crate::error::ManagerError;
use crate::inputs::deposited_snapshot_names;
use crate::dotfiles;
use crate::arch;
use crate::selinux::detect_selinux;
use crate::selinux::SELinuxMode;

/// A path rendered for `info`, flagged `(MISSING)` when it is absent on disk so
/// a half-built environment is obvious.
pub(crate) fn annotate_missing(p: &std::path::Path) -> String {
    if p.exists() {
        p.display().to_string()
    } else {
        format!("{} (MISSING)", p.display())
    }
}

/// The env's Dockerfile path to surface in `info`, or None. Present when the env
/// records a custom recipe (`ec.dockerfile`) OR the requirement-derived build
/// persisted a documentation copy on disk. Single source of truth so the human
/// and JSON `info` renderings cannot drift.
pub(crate) fn info_dockerfile_path(scope: Scope, name: &str, has_custom_recipe: bool) -> Option<std::path::PathBuf> {
    let p = cfg::env_dockerfile_path(scope, name);
    if has_custom_recipe || p.exists() {
        Some(p)
    } else {
        None
    }
}

/// The env-related variables a `run`/`serve` process sees, with the values it
/// sees them as: host paths natively, in-container paths under a container.
/// Mirrors the exports set by `native_run_command` and `run_config`; kept here
/// so `info` reflects what actually reaches the process.
pub(crate) fn info_env_exports(
    scope: Scope,
    data_dir: &std::path::Path,
    name: &str,
    engine: Option<ContainerEngine>,
) -> Vec<(String, String)> {
    match engine {
        // Native: native_run_command exports MORLOC_HOME, the managed-env trio,
        // MORLOC_STRICT_CONDA and (best-effort) MORLOC_PIXI. It does NOT export
        // MORLOC_STATE (the nexus defaults that to MORLOC_HOME internally), so it
        // is not listed here.
        None => {
            let mut v = vec![("MORLOC_HOME".to_string(), data_dir.display().to_string())];
            let morloc_bin = cfg::read_native_runtime(scope, name)
                .ok()
                .and_then(|rt| rt.morloc_bin)
                .unwrap_or_else(|| std::path::PathBuf::from("morloc"));
            // Without an agent `run` refuses to launch, so nothing is exported.
            if let Ok(hook) = provision::mim_agent_for_host(scope) {
                v.extend(managed_env_vars(name, data_dir, &morloc_bin, &hook));
            }
            v.push((envagent::ENV_STRICT_CONDA.to_string(), "1".to_string()));
            if let Some(pixi) = locate_pixi(scope) {
                v.push(("MORLOC_PIXI".to_string(), pixi.display().to_string()));
            }
            v
        }
        Some(e) => {
            let mut v = vec![
                ("MORLOC_HOME".to_string(), paths::CONTAINER_MORLOC_HOME.to_string()),
                ("MORLOC_STATE".to_string(), paths::CONTAINER_MORLOC_STATE.to_string()),
            ];
            if e.is_oci() {
                v.push(("HOME".to_string(), paths::CONTAINER_HOME.to_string()));
                v.extend(paths::oci_managed_markers());
            } else {
                // Apptainer mounts the host $HOME and sets none of the OCI-only vars.
                v.push(("HOME".to_string(), "<host $HOME>".to_string()));
            }
            v
        }
    }
}

/// The languages the environment provisions -- the union across the installed
/// baseline (per-program specs plus the `--lang` toolchain pins), one entry per
/// language with its version constraint when one is pinned.
pub(crate) fn info_languages(ctx: &envstore::EnvContext) -> Vec<String> {
    let specs = ctx.gather_installed().unwrap_or_default();
    let mut by_lang: std::collections::BTreeMap<String, Option<String>> =
        std::collections::BTreeMap::new();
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

/// Language-runtime versions found in the solved world, for the `info` summary --
/// e.g. `["python 3.12.4 (pinned)", "rust 1.83.0 (on demand)"]`. Each is tagged
/// PINNED (a persistent `--lang` baseline language, kept even when unused) or ON
/// DEMAND (provisioned automatically because a built module used it). The
/// runtime-package -> language map is shared with `doctor` via
/// `pixi::runtime_languages` so the two cannot drift.
pub(crate) fn info_runtimes(locked: &[pixi::LockedPackage], pinned: &[String]) -> Vec<String> {
    // `--lang` pins store the short code `py`; the solved runtime reports `python`.
    let is_pinned =
        |lang: &str| pinned.iter().any(|p| p == lang || (p == "py" && lang == "python"));
    pixi::runtime_languages(locked)
        .into_iter()
        .map(|(lang, ver)| {
            let tag = if is_pinned(lang) { "pinned" } else { "on demand" };
            format!("{lang} {ver} ({tag})")
        })
        .collect()
}

/// The bracketed marks after a listed env's name: its version (or dev status),
/// plus its architecture when the image is not native to this machine, since
/// that is the one case where running it means emulation.
pub(crate) fn env_version_marker(e: &environment::EnvInfo) -> String {
    let mut marks: Vec<String> = match &e.morloc_version {
        Some(v) if e.is_dev => vec!["dev".to_string(), format!("stdlib {}", v.to_string())],
        Some(v) => vec![v.to_string()],
        None if e.is_dev => vec!["dev".to_string()],
        None => Vec::new(),
    };
    if let Some(a) = e.arch.filter(|a| a.is_foreign_to_host()) {
        marks.push(a.to_string());
    }
    if marks.is_empty() {
        String::new()
    } else {
        format!(" [{}]", marks.join(", "))
    }
}

/// `mim info`: the host's configuration and environments, or one
/// environment in detail.
pub(super) fn info(name: Option<String>, system: bool, packages: bool, json: bool) -> crate::error::Result<()> {
    if let Some(env_name) = name {
        // Detailed info for a specific environment
        let scope = if system {
            if !cfg::env_config_path(Scope::System, &env_name).is_file() {
                return Err(ManagerError::EnvironmentNotFound(format!(
                    "{env_name} (in system scope)"
                )));
            }
            Scope::System
        } else {
            cfg::find_env_scope(&env_name)?
        };
        let ec = cfg::read_env_config(scope, &env_name)?;
        let data_dir = cfg::env_data_dir(scope, &env_name);
        let is_default = environment::effective_default() == Some((env_name.clone(), scope));

        let engine = ec.backend.container_engine();
        let info_arch = ec.oci_arch().ok().flatten();
        let is_oci = matches!(engine, Some(e) if e.is_oci());
        let scope_str = match scope { Scope::Local => "local", Scope::System => "system" };
        // Folders (host paths). Natively the runtime shares the data dir;
        // a container stages the runtime under `runtime/`. The requirements
        // store, pixi project, cache, and (OCI) shell home all sit under it.
        let dep_ctx = envstore::EnvContext::new(&data_dir);
        let requirements_dir = dep_ctx.requirements_dir();
        let pixi_dir = dep_ctx.pixi_dir();
        let cache_dir = data_dir.join("cache");
        let config_path = cfg::env_config_path(scope, &env_name);
        let runtime_host = match engine {
            Some(_) => data_dir.join("runtime"),
            None => data_dir.clone(),
        };
        // The EFFECTIVE home: a configured host mount shadows the
        // env-owned `<data_dir>/home` for every run, shell and serve.
        let home_dir = if is_oci { Some(cfg::effective_env_home(&ec, &data_dir)) } else { None };
        // Provisioned yet? Native writes a runtime record on success; a
        // container env has a built image.
        let materialized = match engine {
            None => cfg::read_native_runtime(scope, &env_name).is_ok(),
            Some(_) => ec.built_image.is_some(),
        };
        let exports = info_env_exports(scope, &data_dir, &env_name, engine);
        let languages = info_languages(&dep_ctx);
        let pinned_langs = dep_ctx.pinned_languages().unwrap_or_default();
        let installed = dep_ctx.installed_program_names().unwrap_or_default();
        let module_pins = deposited_snapshot_names(&data_dir);
        // The recorded dotfiles copy, if any. Reported so `--no-dotfiles`
        // names state the user can see first.
        let dotfiles_manifest = dotfiles::read_manifest(&data_dir);
        // The actual solved world from pixi.lock (host-side for every
        // backend). Empty if the env has not been solved yet.
        let platform = morloc_deps::platform::conda_platform();
        let locked = pixi::locked_packages(&pixi_dir, &platform).unwrap_or_default();

        if packages && json {
            // `--packages --json`: just the package list, nothing else.
            println!("{}", serde_json::to_string_pretty(&locked).unwrap());
        } else if packages {
            // `--packages`: the full locked world, one per line.
            if locked.is_empty() {
                println!("No packages: environment not solved yet (run `update`).");
            } else {
                println!("Packages (locked, {}):", locked.len());
                for p in &locked {
                    println!("  {:<28} {:<14} [{}]", p.name, p.version, p.kind);
                }
            }
        } else if json {
            #[derive(serde::Serialize)]
            struct Folders {
                data_dir: String,
                runtime: String,
                pixi: String,
                requirements: String,
                cache: String,
                #[serde(skip_serializing_if = "Option::is_none")]
                home: Option<String>,
                /// Set only when `home` is a host directory bind-mounted
                /// as $HOME, which `rm` never deletes.
                #[serde(skip_serializing_if = "Option::is_none")]
                mount_home: Option<String>,
                config: String,
            }
            // `languages`/`installed`/`pinned` are the morloc-DECLARED
            // intent; `packages` is the ACTUAL solved world from pixi.lock.
            #[derive(serde::Serialize)]
            struct Deps {
                languages: Vec<String>,
                /// The persistent baseline: languages kept installed even
                /// when unused (`--lang`). A solved language not listed
                /// here was provisioned on demand.
                pinned: Vec<String>,
                installed: Vec<String>,
                #[serde(skip_serializing_if = "Vec::is_empty")]
                system_packages: Vec<String>,
                #[serde(skip_serializing_if = "Vec::is_empty")]
                conda_packages: Vec<String>,
                /// Deposited module-pin files, by name. These are the
                /// names `modify --no-modules-file` accepts.
                #[serde(skip_serializing_if = "Vec::is_empty")]
                module_pins: Vec<String>,
                packages: Vec<pixi::LockedPackage>,
            }
            // Container-only image/recipe detail (includes the engine flags,
            // which are meaningless natively and so omitted there).
            #[derive(serde::Serialize)]
            struct Container {
                #[serde(skip_serializing_if = "Option::is_none")]
                image: Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")]
                base_image: Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")]
                shm_size: Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")]
                dockerfile: Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")]
                base_sif: Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")]
                layered_sif: Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")]
                deffile: Option<String>,
                flags: FlagConfig,
            }
            // For a dev env, `morloc_version` is the STDLIB BASE; the
            // source tree (the developer builds the compiler from it) is here.
            #[derive(serde::Serialize)]
            struct DevInfo {
                source: String,
            }
            // For a local-runtime env, `morloc_version` is the adopted
            // binary's `x.y.z-local`; the runtime dir is here.
            #[derive(serde::Serialize)]
            struct LocalRuntimeInfo {
                source: String,
            }
            /// The corporate CA bundle this env trusts, if any: the host
            /// SOURCE path (mim reads it and never owns it) plus the
            /// fingerprints materialized from it.
            #[derive(serde::Serialize)]
            struct CertInfo {
                source: String,
                fingerprints: Vec<String>,
            }
            /// The dotfiles copied into this env's home: where they came
            /// from and how many files the copy still accounts for.
            #[derive(serde::Serialize)]
            struct DotfilesInfo {
                source: String,
                files: usize,
            }
            #[derive(serde::Serialize)]
            struct InfoDetail {
                name: String,
                scope: String,
                is_default: bool,
                backend: String,
                #[serde(skip_serializing_if = "Option::is_none")]
                arch: Option<arch::Arch>,
                #[serde(skip_serializing_if = "Option::is_none")]
                morloc_version: Option<Version>,
                #[serde(skip_serializing_if = "Option::is_none")]
                dev: Option<DevInfo>,
                #[serde(skip_serializing_if = "Option::is_none")]
                local_runtime: Option<LocalRuntimeInfo>,
                materialized: bool,
                folders: Folders,
                environment: std::collections::BTreeMap<String, String>,
                dependencies: Deps,
                #[serde(skip_serializing_if = "Option::is_none")]
                cert_bundle: Option<CertInfo>,
                #[serde(skip_serializing_if = "Option::is_none")]
                dotfiles: Option<DotfilesInfo>,
                #[serde(skip_serializing_if = "Option::is_none")]
                container: Option<Container>,
            }
            let container = engine.map(|e| {
                let dockerfile = info_dockerfile_path(scope, &env_name, ec.dockerfile.is_some())
                    .map(|p| p.display().to_string());
                let deffile = ec.singularity_def.as_ref().map(|_| {
                    cfg::env_deffile_path(scope, &env_name).display().to_string()
                });
                // .sif paths only apply under Apptainer.
                let (base_sif, layered_sif) = match e {
                    ContainerEngine::Apptainer => (ec.base_sif.clone(), ec.layered_sif.clone()),
                    _ => (None, None),
                };
                Container {
                    image: ec.built_image.clone(),
                    // Base image (the OCI FROM) applies only under docker/podman.
                    base_image: if e.is_oci() { Some(ec.base_image.clone()) } else { None },
                    // SHM size is honored only under docker/podman.
                    shm_size: if e.is_oci() { Some(ec.shm_size.clone()) } else { None },
                    dockerfile,
                    base_sif,
                    layered_sif,
                    deffile,
                    flags: cfg::read_flag_config(scope, &env_name).unwrap_or_default(),
                }
            });
            let output = InfoDetail {
                name: ec.name.clone(),
                scope: scope_str.to_string(),
                is_default,
                backend: ec.backend.label().to_string(),
                arch: info_arch,
                morloc_version: ec.morloc_version.clone(),
                dev: ec.dev.as_ref().map(|d| DevInfo {
                    source: d.source.clone(),
                }),
                local_runtime: ec.local_runtime.as_ref().map(|l| LocalRuntimeInfo {
                    source: l.source.clone(),
                }),
                materialized,
                folders: Folders {
                    data_dir: data_dir.display().to_string(),
                    runtime: runtime_host.display().to_string(),
                    pixi: pixi_dir.display().to_string(),
                    requirements: requirements_dir.display().to_string(),
                    cache: cache_dir.display().to_string(),
                    home: home_dir.as_ref().map(|h| h.display().to_string()),
                    mount_home: ec.mount_home.clone(),
                    config: config_path.display().to_string(),
                },
                environment: exports.into_iter().collect(),
                dependencies: Deps {
                    languages,
                    pinned: pinned_langs.clone(),
                    installed,
                    system_packages: ec.system_packages.clone(),
                    conda_packages: ec.conda_packages.clone(),
                    module_pins: module_pins.clone(),
                    packages: locked,
                },
                cert_bundle: ec.cert_bundle.as_ref().map(|src| CertInfo {
                    source: src.clone(),
                    fingerprints: ec.cert_fingerprints.clone(),
                }),
                dotfiles: dotfiles_manifest.as_ref().map(|m| DotfilesInfo {
                    source: m.source.clone(),
                    files: m.files.len(),
                }),
                container,
            };
            println!("{}", serde_json::to_string_pretty(&output).unwrap());
        } else {
            println!("Name:      {}", ec.name);
            println!("Scope:     {scope_str}");
            println!("Default:   {}", if is_default { "yes" } else { "no" });
            println!("Backend:   {}", ec.backend.label());
            if let Some(a) = info_arch {
                let how = if a.is_foreign_to_host() { "emulated on this host" } else { "native" };
                println!("Arch:      {a}  ({how})");
            }
            if let Some(ref dev) = ec.dev {
                // A dev env: the version below is the stdlib base; the compiler
                // is built by the developer from the source tree.
                println!("Mode:      dev (compiler built from source by developer)");
                println!("  Source:      {}", dev.source);
            }
            if let Some(ref lr) = ec.local_runtime {
                // A local-runtime env: the version below is the adopted binary's
                // `x.y.z-local`; the runtime dir is a developer-owned path.
                println!("Mode:      local runtime (adopted from a local build)");
                println!("  Runtime:     {}", lr.source);
            }
            if let Some(ref ver) = ec.morloc_version {
                let what = if ec.is_dev() { "Stdlib" } else { "Morloc" };
                println!("{what}:    {}", ver);
            }
            println!(
                "Status:    {}",
                if materialized { "materialized" } else { "not materialized (run `update`)" }
            );
            // The CA bundle is shown as its host SOURCE path: mim reads
            // that file and materializes copies under the data dir, but
            // never owns or modifies the source.
            if let Some(ref src) = ec.cert_bundle {
                println!(
                    "CA bundle: {src}  ({} certificate(s), source not owned by mim)",
                    ec.cert_fingerprints.len()
                );
            }
            if let Some(ref m) = dotfiles_manifest {
                println!(
                    "Dotfiles:  {}  ({} file(s); `modify --no-dotfiles` takes them back)",
                    m.source,
                    m.files.len()
                );
            }

            println!();
            println!("Folders (host):");
            println!("  Data dir:     {}", data_dir.display());
            match engine {
                // Native shares one dir for runtime and state.
                None => println!("  Runtime:      {}  (shared with state)", runtime_host.display()),
                Some(_) => println!("  Runtime:      {}", runtime_host.display()),
            }
            println!("  Pixi:         {}", pixi_dir.display());
            println!("  Requirements: {}", requirements_dir.display());
            println!("  Cache:        {}", cache_dir.display());
            if let Some(ref h) = home_dir {
                match ec.mount_home {
                    Some(_) => println!(
                        "  Home:         {}  (host-mounted $HOME; kept by `mim rm`)",
                        h.display()
                    ),
                    None => println!(
                        "  Home:         {}  (shell $HOME; drop dotfiles here)",
                        h.display()
                    ),
                }
            }
            println!("  Config:       {}", config_path.display());

            println!();
            println!("Environment (exported into run/serve):");
            for (k, v) in &exports {
                println!("  {k}={v}");
            }

            println!();
            println!("Dependencies (locked):");
            if locked.is_empty() {
                println!("  not solved yet (run `update`)");
            } else {
                let runtimes = info_runtimes(&locked, &pinned_langs);
                if !runtimes.is_empty() {
                    println!("  Languages:  {}", runtimes.join(", "));
                }
                println!(
                    "  {} packages in the solved world (`info {} --packages` for the full list)",
                    locked.len(),
                    env_name
                );
            }
            // morloc-declared intent, shown only when present (distinct from
            // the actual solved world above).
            if !installed.is_empty() {
                println!("  Programs:   {}", installed.join(", "));
            }
            // The persistent baseline: languages kept installed even when
            // no module uses them (the solved `Languages:` above tags each
            // as pinned or on-demand).
            if !pinned_langs.is_empty() {
                println!("  Pinned:     {}", pinned_langs.join(", "));
            }
            if !ec.system_packages.is_empty() {
                println!("  System:     {}", ec.system_packages.join(" "));
            }
            if !ec.conda_packages.is_empty() {
                println!("  Conda:      {}", ec.conda_packages.join(" "));
            }
            // Deposited module-pin files, by the name `modify
            // --no-modules-file` takes.
            if !module_pins.is_empty() {
                println!("  Pin files:  {}", module_pins.join(", "));
            }

            // Container image + recipe detail (docker/podman/apptainer only).
            // Missing on-disk artifacts are flagged so a half-built env is
            // obvious.
            match engine {
                Some(ContainerEngine::Docker) | Some(ContainerEngine::Podman) => {
                    println!();
                    println!("Container:");
                    if let Some(ref img) = ec.built_image {
                        println!("  Image:        {img}");
                    }
                    println!("  Base image:   {}", ec.base_image);
                    println!("  SHM size:     {}", ec.shm_size);
                    println!("  Dockerfile:   {}", match info_dockerfile_path(scope, &env_name, ec.dockerfile.is_some()) {
                        Some(p) => annotate_missing(&p),
                        None => "none".to_string(),
                    });
                }
                Some(ContainerEngine::Apptainer) => {
                    println!();
                    println!("Container:");
                    if let Some(ref img) = ec.built_image {
                        println!("  Image:        {img}  (OCI fallback)");
                    }
                    println!("  Base SIF:     {}", match ec.base_sif {
                        Some(ref p) => annotate_missing(std::path::Path::new(p)),
                        None => "none".to_string(),
                    });
                    if let Some(ref p) = ec.layered_sif {
                        println!("  Layered SIF:  {}", annotate_missing(std::path::Path::new(p)));
                    }
                    println!("  Def file:     {}", match ec.singularity_def {
                        Some(_) => annotate_missing(&cfg::env_deffile_path(scope, &env_name)),
                        None => "none".to_string(),
                    });
                    // A Dockerfile, if present, is the OCI-fallback recipe.
                    if ec.dockerfile.is_some() {
                        println!(
                            "  Dockerfile:   {} (OCI fallback)",
                            annotate_missing(&cfg::env_dockerfile_path(scope, &env_name))
                        );
                    }
                }
                // Native environments have no container section.
                None => {}
            }
            // The engine flag file, and what it materializes to for this
            // engine, so a flag applied to every launch is visible here
            // and not only in the engine's own output.
            if let Some(e) = engine {
                let path = cfg::env_flags_yaml_path(scope, &env_name);
                if path.is_file() {
                    println!("  Flags:        {}", path.display());
                    let fc = cfg::read_flag_config(scope, &env_name).unwrap_or_default();
                    for (label, phase) in [
                        ("build", Phase::Build),
                        ("run", Phase::Run),
                        ("start", Phase::Start),
                    ] {
                        let flags = fc.materialize(phase, e);
                        if !flags.is_empty() {
                            println!("    {label:<6}      {}", flags.join(" "));
                        }
                    }
                } else {
                    println!("  Flags:        none (`mim modify --flagfile <file>` to add)");
                }
            }
        }
    } else {
        // Overview
        let local_cfg = cfg::read_config::<Config>(&cfg::config_path(Scope::Local)).ok();
        let system_cfg = cfg::read_config::<Config>(&cfg::config_path(Scope::System)).ok();
        let se_mode = detect_selinux();

        let default_env = environment::resolve_default_environment()
            .map(|(name, _, _)| name)
            .unwrap_or_else(|_| "none".to_string());

        let se_str = match se_mode {
            SELinuxMode::Enforcing => "enforcing",
            SELinuxMode::Permissive => "permissive",
            SELinuxMode::Disabled => "not detected",
        };

        if json {
            #[derive(serde::Serialize)]
            struct DirInfo { path: String, exists: bool }
            #[derive(serde::Serialize)]
            struct InfoOverview {
                default: String,
                local_engine: String,
                system_engine: String,
                selinux: String,
                directories: std::collections::BTreeMap<String, DirInfo>,
                local: Vec<environment::EnvInfo>,
                system: Vec<environment::EnvInfo>,
            }
            let mut directories = std::collections::BTreeMap::new();
            for (label, path) in [
                ("config_local", cfg::config_dir(Scope::Local)),
                ("data_local", cfg::data_dir(Scope::Local)),
                ("config_system", cfg::config_dir(Scope::System)),
                ("data_system", cfg::data_dir(Scope::System)),
            ] {
                directories.insert(label.to_string(), DirInfo {
                    path: path.display().to_string(),
                    exists: path.is_dir(),
                });
            }
            let output = InfoOverview {
                default: default_env.clone(),
                local_engine: local_cfg.as_ref().map(|c| c.backend.label()).unwrap_or("unset").to_string(),
                system_engine: system_cfg.as_ref().map(|c| c.backend.label()).unwrap_or("unset").to_string(),
                selinux: se_str.to_string(),
                directories,
                local: environment::list_environments(Scope::Local, environment::default_in(Scope::Local).as_deref()),
                system: environment::list_environments(Scope::System, environment::default_in(Scope::System).as_deref()),
            };
            println!("{}", serde_json::to_string_pretty(&output).unwrap());
        } else {
            println!("Default:        {default_env}");
            println!("Local engine:   {}",
                local_cfg.as_ref().map(|c| c.backend.label()).unwrap_or("unset"));
            println!("System engine:  {}",
                system_cfg.as_ref().map(|c| c.backend.label()).unwrap_or("unset"));
            println!("SELinux:        {se_str}");

            let dirs = [
                ("Config (local)", cfg::config_dir(Scope::Local)),
                ("Data (local)", cfg::data_dir(Scope::Local)),
                ("Config (system)", cfg::config_dir(Scope::System)),
                ("Data (system)", cfg::data_dir(Scope::System)),
            ];
            println!("\nDirectories:");
            for (label, path) in &dirs {
                let status = if path.is_dir() { "exists" } else { "not found" };
                println!("  {:<20} {} ({})", label, path.display(), status);
            }

            let local_envs = environment::list_environments(
                Scope::Local, environment::default_in(Scope::Local).as_deref(),
            );
            println!("\nLocal environments:");
            if local_envs.is_empty() {
                println!("  (none)");
            } else {
                for e in &local_envs {
                    let default_mark = if e.is_default { " (default)" } else { "" };
                    let ver_mark = env_version_marker(e);
                    println!("  {}{}{}", e.name, ver_mark, default_mark);
                }
            }

            let system_envs = environment::list_environments(
                Scope::System, environment::default_in(Scope::System).as_deref(),
            );
            if !system_envs.is_empty() {
                println!("\nSystem environments:");
                for e in &system_envs {
                    let default_mark = if e.is_default { " (default)" } else { "" };
                    let ver_mark = env_version_marker(e);
                    println!("  {}{}{}", e.name, ver_mark, default_mark);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch;

    #[test]
    fn info_runtimes_tags_pinned_vs_on_demand() {
        let locked = vec![
            pixi::LockedPackage { name: "python".to_string(), version: "3.12.4".to_string(), kind: "conda".to_string() },
            pixi::LockedPackage { name: "rust".to_string(), version: "1.83.0".to_string(), kind: "conda".to_string() },
        ];
        // `py` is pinned (note the short-code -> `python` runtime normalization);
        // rust is present but unpinned, so it reads as on-demand.
        let out = info_runtimes(&locked, &["py".to_string()]);
        assert_eq!(out, vec![
            "python 3.12.4 (pinned)".to_string(),
            "rust 1.83.0 (on demand)".to_string(),
        ]);
    }

    #[test]
    fn env_version_marker_flags_dev() {
        let dev = environment::EnvInfo {
            name: "d".to_string(),
            morloc_version: Some(Version::new(0, 96, 0)),
            is_default: false,
            is_dev: true,
            arch: None,
        };
        assert_eq!(env_version_marker(&dev), " [dev, stdlib 0.96.0]");
        let rel = environment::EnvInfo {
            name: "r".to_string(),
            morloc_version: Some(Version::new(0, 98, 0)),
            is_default: false,
            is_dev: false,
            arch: None,
        };
        assert_eq!(env_version_marker(&rel), " [0.98.0]");
    }

    #[test]
    fn env_version_marker_names_only_a_foreign_arch() {
        let host = arch::Arch::host().unwrap();
        let foreign = arch::Arch::foreign_to_host();
        let mut e = environment::EnvInfo {
            name: "r".to_string(),
            morloc_version: Some(Version::new(0, 98, 0)),
            is_default: false,
            is_dev: false,
            arch: Some(host),
        };
        // Native to this machine: nothing to flag.
        assert_eq!(env_version_marker(&e), " [0.98.0]");
        e.arch = Some(foreign);
        assert_eq!(env_version_marker(&e), format!(" [0.98.0, {foreign}]"));
        e.morloc_version = None;
        assert_eq!(env_version_marker(&e), format!(" [{foreign}]"));
    }

    /// `info` lists every managed-env variable a native run exports.
    #[test]
    fn info_lists_the_native_runners_managed_exports() {
        let tmp = tempfile::tempdir().unwrap();
        cfg::test_roots::set(tmp.path());
        let keys: Vec<String> = info_env_exports(Scope::Local, tmp.path(), "n", None)
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        for k in [
            "MORLOC_HOME",
            "MORLOC_ENV",
            "MORLOC_BUILD_HOOK",
            "MORLOC_BIN",
            "MORLOC_STRICT_CONDA",
        ] {
            assert!(keys.iter().any(|x| x == k), "{k} missing from {keys:?}");
        }
    }
}
