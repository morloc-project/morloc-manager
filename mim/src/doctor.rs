use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config as cfg;
use crate::container::{container_run_quiet, engine_executable, image_exists_locally, RunConfig};
use crate::environment;
use crate::error::Result;
use crate::types::*;

#[derive(serde::Serialize)]
pub struct CheckResult {
    pub category: String,
    pub result: String,
    pub message: String,
}

#[derive(serde::Serialize)]
pub struct DoctorSummary {
    pub ok: u32,
    pub warnings: u32,
    pub errors: u32,
}

struct Counts {
    ok: u32,
    warn: u32,
    fail: u32,
    json_mode: bool,
    current_category: String,
    checks: Vec<CheckResult>,
}

impl Counts {
    fn new(json_mode: bool) -> Self {
        Self { ok: 0, warn: 0, fail: 0, json_mode, current_category: String::new(), checks: Vec::new() }
    }

    fn set_category(&mut self, cat: &str) {
        self.current_category = cat.to_string();
    }

    fn pass(&mut self, msg: &str) {
        self.ok += 1;
        if self.json_mode {
            self.checks.push(CheckResult {
                category: self.current_category.clone(),
                result: "ok".to_string(),
                message: msg.to_string(),
            });
        } else {
            // anstream strips the ANSI when stdout is not a TTY (and honors
            // NO_COLOR), matching the rest of mim's coloured output.
            anstream::println!("  \x1b[1;32m[ok]\x1b[0m {msg}");
        }
    }

    fn warn(&mut self, msg: &str) {
        self.warn += 1;
        if self.json_mode {
            self.checks.push(CheckResult {
                category: self.current_category.clone(),
                result: "warning".to_string(),
                message: msg.to_string(),
            });
        } else {
            anstream::println!("  \x1b[1;33m[!!]\x1b[0m {msg}");
        }
    }

    fn fail(&mut self, msg: &str) {
        self.fail += 1;
        if self.json_mode {
            self.checks.push(CheckResult {
                category: self.current_category.clone(),
                result: "error".to_string(),
                message: msg.to_string(),
            });
        } else {
            anstream::println!("  \x1b[1;31m[EE]\x1b[0m {msg}");
        }
    }

    fn skip(&mut self, msg: &str) {
        if self.json_mode {
            self.checks.push(CheckResult {
                category: self.current_category.clone(),
                result: "skipped".to_string(),
                message: msg.to_string(),
            });
        } else {
            // Skips are low-signal; dim the whole line.
            anstream::println!("  \x1b[2m[--] {msg}\x1b[0m");
        }
    }
}

/// A "<n> <label>" summary segment, coloured with `ansi` only when non-zero (so
/// "0 errors" stays neutral rather than glowing red). anstream strips the codes
/// off a non-TTY.
fn color_count(n: u32, label: &str, ansi: &str) -> String {
    if n > 0 {
        format!("\x1b[{ansi}m{n} {label}\x1b[0m")
    } else {
        format!("{n} {label}")
    }
}

/// Print the final `N passed, M warnings, K errors` line (green pass count;
/// warnings/errors coloured only when non-zero).
fn print_summary_line(ok: u32, warn: u32, fail: u32) {
    anstream::println!(
        "\x1b[1;32m{ok} passed\x1b[0m, {}, {}",
        color_count(warn, "warnings", "1;33"),
        color_count(fail, "errors", "1;31"),
    );
}

pub fn doctor(
    engine: ContainerEngine,
    verbose: bool,
    env_name: &str,
    scope: Scope,
    ec: &EnvironmentConfig,
    deep: bool,
    strict: bool,
    slurm: bool,
    json_mode: bool,
) -> Result<()> {
    let scope_str = match scope {
        Scope::Local => "local",
        Scope::System => "system",
    };
    let engine_str = match engine {
        ContainerEngine::Docker => "docker",
        ContainerEngine::Podman => "podman",
        ContainerEngine::Apptainer => "apptainer",
    };

    if !json_mode {
        println!("Environment: {env_name} ({scope_str})");
        println!("Engine:      {engine_str}");
        println!();
    }

    let mut c = Counts::new(json_mode);
    let data_dir = cfg::env_data_dir(scope, env_name);

    // ==== Prerequisites ====
    if !json_mode { println!("Prerequisites"); }
    c.set_category("prerequisites");
    check_engine(&mut c, engine);
    check_base_image(&mut c, engine, &ec.base_image);
    check_built_image(&mut c, engine, ec, scope, env_name);
    check_cert_bundle(&mut c, ec);
    check_mount_home(&mut c, ec);
    check_data_dirs(&mut c, ec, &data_dir);
    check_file_readability(&mut c, ec, &data_dir);

    // ==== Manifests ====
    if !json_mode { println!("\nManifests"); }
    c.set_category("manifests");
    check_manifests(&mut c, &data_dir, expected_manifest_version(ec));

    // ==== Dependencies ====
    c.set_category("dependencies");
    check_extras_store_consistency(&mut c, ec, &data_dir);

    // ==== Deep checks ====
    c.set_category("deep");
    if deep {
        if !json_mode { println!("\nDeep checks"); }
        check_morloc_version(&mut c, engine, ec);
        check_programs_deep(&mut c, engine, verbose, ec, &data_dir);
        check_extra_loadability_container(&mut c, engine, ec, &data_dir);
    } else {
        if !json_mode { println!("\nDeep checks"); }
        c.skip("Use --deep to run container-side checks");
    }

    // ==== SLURM-bridge prerequisites (opt-in via --slurm) ====
    if slurm {
        if !json_mode { println!("\nSLURM bridge"); }
        c.set_category("slurm");
        check_slurm_prereqs(&mut c, engine, ec, scope, env_name);
    }

    let fail_count = c.fail;
    let warn_count = c.warn;

    if json_mode {
        #[derive(serde::Serialize)]
        struct DoctorOutput {
            environment: String,
            scope: String,
            engine: String,
            checks: Vec<CheckResult>,
            summary: DoctorSummary,
        }
        let output = DoctorOutput {
            environment: env_name.to_string(),
            scope: scope_str.to_string(),
            engine: engine_str.to_string(),
            checks: c.checks,
            summary: DoctorSummary { ok: c.ok, warnings: warn_count, errors: fail_count },
        };
        println!("{}", serde_json::to_string_pretty(&output).unwrap());
    } else {
        // ==== Summary ====
        println!();
        print_summary_line(c.ok, warn_count, fail_count);
    }

    if fail_count > 0 {
        return Err(crate::error::ManagerError::DoctorFailed(fail_count));
    }
    if strict && warn_count > 0 {
        return Err(crate::error::ManagerError::DoctorFailed(warn_count));
    }
    Ok(())
}

/// Native-backend doctor: host-side health checks (no container engine). Reuses
/// the backend-neutral data-dir / readability / manifest checks and adds native
/// toolchain + runtime probes.
pub fn native_doctor(
    _verbose: bool,
    env_name: &str,
    scope: Scope,
    ec: &EnvironmentConfig,
    deep: bool,
    strict: bool,
    json_mode: bool,
) -> Result<()> {
    let scope_str = match scope {
        Scope::Local => "local",
        Scope::System => "system",
    };
    if !json_mode {
        println!("Environment: {env_name} ({scope_str})");
        println!("Backend:     native");
        println!();
        println!("Prerequisites");
    }

    let mut c = Counts::new(json_mode);
    let data_dir = cfg::env_data_dir(scope, env_name);
    let pixi_dir = data_dir.join("pixi");
    // Read the native runtime record once; the toolchain/version/linkage checks
    // all key off its captured activation env-map.
    let rt = cfg::read_native_runtime(scope, env_name).ok();

    c.set_category("prerequisites");
    check_data_dirs(&mut c, ec, &data_dir);
    check_file_readability(&mut c, ec, &data_dir);
    check_cert_bundle(&mut c, ec);
    check_native_runtime(&mut c, env_name, rt.as_ref());
    check_fhs_sandbox(&mut c, rt.as_ref());
    let administers = scope == Scope::Local || cfg::dir_writable(&cfg::data_dir(Scope::System));
    check_state(&mut c, &data_dir, administers);
    if let Some(ref rt) = rt {
        check_activation_toolchain(&mut c, rt);
    }
    check_pixi_present(&mut c, scope);

    if !json_mode { println!("\nRuntime"); }
    c.set_category("runtime");
    check_core_artifacts(&mut c, &data_dir);
    let (langs, lock_present) = detect_languages(&pixi_dir);
    if lock_present {
        check_runtime_artifacts(&mut c, &data_dir, &langs);
    } else {
        c.warn("cannot inventory language stacks: no pixi.lock (env not solved; re-run: mim update)");
    }
    if let Some(ref rt) = rt {
        check_linkage(&mut c, &data_dir, rt);
        check_extra_loadability(&mut c, ec, &pixi_dir, rt);
    }

    if !json_mode { println!("\nVersions"); }
    c.set_category("versions");
    match rt.as_ref() {
        Some(rt) => check_staleness(&mut c, ec, rt),
        None => c.skip("native env not materialized -- no version info"),
    }

    if !json_mode { println!("\nDependencies"); }
    c.set_category("dependencies");
    check_dep_world(&mut c, &pixi_dir);
    check_extras_store_consistency(&mut c, ec, &data_dir);

    if !json_mode { println!("\nManifests"); }
    c.set_category("manifests");
    check_manifests(&mut c, &data_dir, expected_manifest_version(ec));

    if !json_mode { println!("\nDeep checks"); }
    c.set_category("deep");
    if deep {
        check_native_programs(&mut c, &data_dir);
    } else {
        c.skip("Use --deep to check installed program launchers");
    }

    let fail_count = c.fail;
    let warn_count = c.warn;
    if json_mode {
        #[derive(serde::Serialize)]
        struct DoctorOutput {
            environment: String,
            scope: String,
            backend: String,
            checks: Vec<CheckResult>,
            summary: DoctorSummary,
        }
        let output = DoctorOutput {
            environment: env_name.to_string(),
            scope: scope_str.to_string(),
            backend: "native".to_string(),
            checks: c.checks,
            summary: DoctorSummary { ok: c.ok, warnings: warn_count, errors: fail_count },
        };
        println!("{}", serde_json::to_string_pretty(&output).unwrap());
    } else {
        println!();
        print_summary_line(c.ok, warn_count, fail_count);
    }

    if fail_count > 0 {
        return Err(crate::error::ManagerError::DoctorFailed(fail_count));
    }
    if strict && warn_count > 0 {
        return Err(crate::error::ManagerError::DoctorFailed(warn_count));
    }
    Ok(())
}

/// On NixOS the native runtime runs every conda binary inside a `buildFHSEnv`
/// sandbox; verify its launcher (recorded at materialize) still resolves. A record
/// without a wrapper -- a glibc-FHS host, or one materialized before FHS support --
/// is not flagged. When the launcher is gone (e.g. `nix-collect-garbage` reclaimed
/// it), every conda probe below would fail cryptically, so this names the cause.
fn check_fhs_sandbox(c: &mut Counts, rt: Option<&NativeRuntime>) {
    let Some(rt) = rt else { return };
    let Some(w) = rt.fhs_wrapper.as_deref() else { return };
    if Path::new(w).exists() {
        c.pass("FHS sandbox launcher present (NixOS native runtime)");
    } else {
        c.fail(&format!(
            "FHS sandbox launcher missing at {w}; rebuild it with \
             'mim update --env <name>' (nix may have garbage-collected it)"
        ));
    }
}

/// Native materialization health: the runtime record + captured toolchain
/// activation, the conda prefix it points at, and the libmorloc + nexus
/// `morloc init` builds into the env.
fn check_native_runtime(c: &mut Counts, env_name: &str, rt: Option<&NativeRuntime>) {
    match rt {
        Some(rt) => match rt.activation_env.iter().find(|(k, _)| k == "CONDA_PREFIX") {
            Some((_, prefix)) => {
                c.pass("native runtime materialized (toolchain activation captured)");
                if Path::new(prefix).is_dir() {
                    c.pass(&format!("conda toolchain present ({prefix})"));
                } else {
                    c.fail(&format!(
                        "conda prefix missing at {prefix} -- re-run: mim update --env {env_name}"
                    ));
                }
            }
            None => c.warn("runtime record present but no CONDA_PREFIX in the activation env-map"),
        },
        None => c.fail(&format!(
            "native environment not materialized -- run: mim update --env {env_name}"
        )),
    }
}

// ======================================================================
// Native health: artifact inventory, toolchain, versions, deps, state
// ======================================================================

/// Timeout for doctor's activation subprocesses. A hung env binary must not hang
/// doctor; on timeout the call reports "could not run" (None) and doctor moves on.
const CMD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Run `program args` with the captured activation env-map applied, bounded by
/// `CMD_TIMEOUT`. `None` on spawn error or timeout. On timeout the short-lived
/// child (a `--version`/`ldd`) is left to exit on its own; doctor returns
/// promptly rather than blocking on it.
fn run_with_activation(
    rt: &NativeRuntime,
    program: impl AsRef<std::ffi::OsStr>,
    args: &[&str],
) -> Option<std::process::Output> {
    let program = std::path::PathBuf::from(program.as_ref());
    let args: Vec<std::ffi::OsString> =
        args.iter().map(std::ffi::OsString::from).collect();
    let activation = rt.activation_env.clone();
    // On NixOS the probe binary is a conda/glibc ELF that needs the FHS loader, so
    // run it inside the same sandbox the runtime uses -- otherwise its (sandbox-only)
    // activation PATH and the missing loader would make every probe falsely fail.
    let fhs = rt.fhs_wrapper.clone();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let force_path = crate::runner::native::activation_path(&activation);
        let mut cmd = crate::runner::native::native_command(fhs.as_deref(), &program, &args, &cwd, force_path);
        cmd.stdin(std::process::Stdio::null());
        crate::runner::native::apply_activation(&mut cmd, &activation);
        let _ = tx.send(cmd.output());
    });
    match rx.recv_timeout(CMD_TIMEOUT) {
        Ok(Ok(out)) => Some(out),
        _ => None,
    }
}

/// The runtime-store dir this env is bound to, parsed from the activation PATH
/// (materialize prepends `runtimes/<ver>/`).
fn runtime_dir_from_activation(activation: &[(String, String)]) -> Option<PathBuf> {
    let path = activation.iter().find(|(k, _)| k == "PATH").map(|(_, v)| v.as_str())?;
    path.split(':')
        .map(Path::new)
        .find(|p| p.components().any(|c| c.as_os_str() == "runtimes"))
        .map(|p| p.to_path_buf())
}

/// The provisioned runtime version: the first line of the `.provisioned`
/// stamp, else the version segment of the store path
/// (`runtimes/<version>/<triple>/`).
fn runtime_store_version(runtime_dir: &Path) -> Option<String> {
    fs::read_to_string(runtime_dir.join(".provisioned"))
        .ok()
        .and_then(|s| s.lines().next().map(|l| l.trim().to_string()))
        .filter(|s| !s.is_empty())
        .or_else(|| {
            runtime_dir
                .parent()?
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
        })
}

/// The last whitespace token of a `--version` line, parsed as a `Version`.
fn parse_version_output(out: &[u8]) -> Option<Version> {
    Version::from_command_output(&String::from_utf8_lossy(out))
}

/// Activation completeness: the captured activation must export the compiler
/// tools cargo/cc-rs need. Without `$AR`, native C/Rust builds fail with
/// `cc-rs: failed to find tool "ar"`.
fn check_activation_toolchain(c: &mut Counts, rt: &NativeRuntime) {
    let get = |k: &str| {
        rt.activation_env
            .iter()
            .find(|(kk, _)| kk == k)
            .map(|(_, v)| v.as_str())
    };
    let required = ["CC", "CXX", "AR", "RANLIB"];
    let missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|k| get(k).map(|v| v.is_empty()).unwrap_or(true))
        .collect();
    if missing.is_empty() {
        c.pass("toolchain compiler vars exported (CC, CXX, AR, RANLIB)");
    } else {
        c.fail(&format!(
            "activation missing {} -- native C/Rust builds will fail (\"failed to find tool ar\"); re-run: mim update",
            missing.join(", ")
        ));
    }
    // The named tools should exist (bare name -> conda prefix bin; else a path).
    if let Some(prefix) = get("CONDA_PREFIX") {
        let bin = Path::new(prefix).join("bin");
        for var in ["CC", "AR"] {
            if let Some(tool) = get(var) {
                let name = tool.split_whitespace().next().unwrap_or(tool);
                if name.is_empty() {
                    continue;
                }
                let candidate = if name.contains('/') {
                    PathBuf::from(name)
                } else {
                    bin.join(name)
                };
                if !candidate.is_file() {
                    c.warn(&format!(
                        "${var}={name} not found under {} -- toolchain may be incomplete",
                        bin.display()
                    ));
                }
            }
        }
    }
}

/// Pixi presence: locatable without provisioning (never triggers a download).
fn check_pixi_present(c: &mut Counts, scope: Scope) {
    match crate::runner::native::locate_pixi(scope) {
        Some(p) => c.pass(&format!("pixi present ({})", p.display())),
        None => c.warn(
            "pixi not found (MORLOC_PIXI unset and none provisioned) -- dependency solves must provision it",
        ),
    }
}

/// The runtime artifacts `morloc init` builds for `lang`, relative to the env
/// runtime root; `(relpath, is_dir)`.
fn language_artifacts(lang: &str) -> Vec<(&'static str, bool)> {
    // Only the C ABI (core), the C++ static lib + headers, the R binding lib, and
    // the Rust workspace SOURCE land under `<env>`. Notably absent by design: the
    // rust rlibs (built on demand
    // into `cache/rust-build/`), a `lib/R` dir, and the python binding (it lives
    // in the pixi env's site-packages, not `<env>/lib`, so python is not
    // inventoried here).
    match lang {
        "cpp" => vec![
            ("lib/libcppmorloc.a", false),
            ("include/cppmorloc.hpp", false),
            ("include/mlccpptypes", true),
        ],
        // The R binding is a single shared lib (no `lib/R` dir).
        "r" => vec![("lib/librmorloc.so", false)],
        // Rust readiness = the runtime source init persists; the rlibs are
        // compiled on demand, not prebuilt.
        "rust" => vec![("runtime", true)],
        _ => vec![],
    }
}

fn dir_non_empty(p: &Path) -> bool {
    fs::read_dir(p).map(|mut d| d.next().is_some()).unwrap_or(false)
}

/// The core runtime artifacts (built for every env).
fn check_core_artifacts(c: &mut Counts, data_dir: &Path) {
    let mut missing = Vec::new();
    let so = data_dir.join("lib/libmorloc.so");
    let dylib = data_dir.join("lib/libmorloc.dylib");
    if !(so.is_file() || dylib.is_file()) {
        missing.push("libmorloc");
    }
    if !data_dir.join("include/morloc.h").is_file() {
        missing.push("morloc.h");
    }
    if !data_dir.join("bin/morloc-nexus").is_file() {
        missing.push("morloc-nexus");
    }
    if missing.is_empty() {
        c.pass("core runtime present (libmorloc, morloc.h, morloc-nexus)");
    } else {
        c.fail(&format!(
            "core runtime incomplete: missing {} -- re-run: mim update",
            missing.join(", ")
        ));
    }
}

/// Per-language stack inventory. C++ is core (cxx-compiler in the core
/// toolchain); the active languages are inventoried too, but a language with no
/// verified per-env layout (empty `language_artifacts`) is skipped rather than
/// asserted. One line per stack; a miss names the exact absent artifacts.
fn check_runtime_artifacts(c: &mut Counts, data_dir: &Path, langs: &[String]) {
    let mut to_check: Vec<&str> = vec!["cpp"];
    for l in langs {
        to_check.push(l.as_str());
    }
    for lang in to_check {
        let artifacts = language_artifacts(lang);
        // No verified per-env layout for this language yet -> don't assert.
        if artifacts.is_empty() {
            continue;
        }
        let missing: Vec<&str> = artifacts
            .into_iter()
            .filter(|(rel, is_dir)| {
                let p = data_dir.join(rel);
                if *is_dir {
                    !dir_non_empty(&p)
                } else {
                    !p.is_file()
                }
            })
            .map(|(rel, _)| rel)
            .collect();
        if missing.is_empty() {
            c.pass(&format!("{lang} runtime stack present"));
        } else {
            c.fail(&format!(
                "{lang} runtime stack incomplete: missing {} -- re-run: mim update",
                missing.join(", ")
            ));
        }
    }
}

/// The languages this env provisions, read from the solved world (pixi.lock).
/// Returns `(langs, lock_present)`; the lock reflects what `morloc init` actually
/// built, which is exactly what the inventory should be checked against, so its
/// mtime relative to pixi.toml is irrelevant (pixi does not rewrite the lock on an
/// unchanged solve, so that comparison false-positives). The runtime-package ->
/// language mapping is shared with `info` via `pixi::runtime_languages`.
fn detect_languages(pixi_dir: &Path) -> (Vec<String>, bool) {
    if !pixi_dir.join("pixi.lock").is_file() {
        return (Vec::new(), false);
    }
    let platform = morloc_deps::platform::conda_platform();
    let pkgs = morloc_deps::pixi::locked_packages(pixi_dir, &platform).unwrap_or_default();
    let langs = morloc_deps::pixi::runtime_languages(&pkgs)
        .into_iter()
        .map(|(lang, _)| lang.to_string())
        .collect();
    (langs, true)
}

/// Loadability companion to the inventory: presence is not loadability. `ldd`
/// (under the activation, so conda's libs are on the loader path) must resolve
/// every dependency -- an unresolved GLIBC symbol or a broken rpath passes the
/// inventory but crashes at runtime as the cryptic "daemon exited" failures.
fn check_linkage(c: &mut Counts, data_dir: &Path, rt: &NativeRuntime) {
    // Only libmorloc.so (the core C ABI lib) is self-contained enough for a bare
    // ldd: it resolves against libc + the conda toolchain libs via its rpath. The
    // language bindings (librmorloc.so -> libR.so, pymorloc -> libpython) resolve
    // their runtime's libs only inside that runtime's own load context, so ldd on
    // them in isolation reports false "not found"s. This check targets the one
    // artifact whose unresolved symbol IS a real toolchain/GLIBC break.
    let lib = data_dir.join("lib/libmorloc.so");
    if !lib.is_file() {
        return; // core check already reports a missing libmorloc
    }
    let ts = lib.to_string_lossy();
    let out = match run_with_activation(rt, "ldd", &[ts.as_ref()]) {
        Some(out) => out,
        None => return, // ldd unavailable (e.g. macOS) or timed out; skip
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let unresolved = morloc_deps::abi::unresolved_libs(&text);
    if unresolved.is_empty() {
        c.pass("libmorloc resolves its dynamic dependencies");
    } else {
        c.fail(&format!(
            "libmorloc has unresolved dependencies ({}) -- ABI/toolchain mismatch; re-run: mim update",
            unresolved.join("; ")
        ));
    }
}

/// One requested conda extra's loadability result: the (possibly empty) set of
/// shared libraries its binaries could not resolve. Only extras that were actually
/// probed (a real ELF binary that `ldd` traced) are represented -- a library-only
/// extra, a script entry point, or one not yet installed is omitted, so callers
/// never assert on something that wasn't tested.
pub(crate) struct ExtraLoadability {
    pub name: String,
    pub unresolved: Vec<String>,
}

/// Probe each requested conda extra's binaries for unresolved shared libraries.
/// `meta_dir` holds the `conda-meta` records (to map extra -> `bin/*`); the `ldd`
/// closure runs `ldd` on a prefix-relative binary path in the RIGHT context
/// (native activation, or in-container) and returns its stdout, or `None` if the
/// binary was not a real ELF probe (empty output). Unlike morloc's own dlopen-shims,
/// a normal conda CLI tool `ldd`s cleanly, so an unresolved lib is a real broken or
/// mismatched package (the nvim/libunibilium class).
fn probe_extras<F>(meta_dir: &Path, extras: &[String], ldd: F) -> Vec<ExtraLoadability>
where
    F: Fn(&str) -> Option<String>,
{
    // The conda-meta record name (channel-stripped) for each requested extra; a
    // `channel::pkg` spec records under just `pkg` (defensive -- extras are normally
    // bare). One conda-meta scan then resolves every extra's `bin/*` at once.
    let names: Vec<String> = extras
        .iter()
        .map(|spec| {
            let (name, _) = morloc_deps::pixi::split_conda_matchspec(spec);
            name.rsplit("::").next().unwrap_or(name).to_string()
        })
        .collect();
    let bins_by_pkg = morloc_deps::abi::package_binaries(meta_dir, &names);
    let mut findings = Vec::new();
    for (name, bins) in &bins_by_pkg {
        let mut unresolved: Vec<String> = Vec::new();
        let mut probed = false;
        for rel in bins {
            if let Some(stdout) = ldd(rel) {
                probed = true;
                unresolved.extend(morloc_deps::abi::unresolved_libs(&stdout));
            }
        }
        if !probed {
            continue; // nothing ldd-checkable (scripts / static / not installed)
        }
        unresolved.sort();
        unresolved.dedup();
        findings.push(ExtraLoadability { name: name.clone(), unresolved });
    }
    findings
}

/// Native loadability probe: `ldd` each extra binary under the captured activation.
pub(crate) fn probe_extras_native(
    ec: &EnvironmentConfig,
    pixi_dir: &Path,
    rt: &NativeRuntime,
) -> Vec<ExtraLoadability> {
    let prefix = morloc_deps::abi::conda_prefix(pixi_dir);
    probe_extras(&morloc_deps::abi::meta_dir(pixi_dir), &ec.conda_packages, |rel| {
        let bin = prefix.join(rel);
        let path = bin.to_str()?;
        let out = run_with_activation(rt, "ldd", &[path])?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        // ldd traces a real dynamic ELF to STDOUT (exit 0 even with "not found"); a
        // missing file / script / static bin prints to stderr with empty stdout ->
        // NOT a probe, so we never assert on it.
        (out.status.success() || !stdout.is_empty()).then_some(stdout)
    })
}

/// Container loadability probe: `ldd` each extra binary INSIDE the image, where its
/// shared libraries live. The records are read host-side from the mirror the
/// environment's materialization leaves beside its pixi manifest, since the
/// prefix itself is an engine volume; the binary is probed at its in-container
/// path with that volume mounted (activated by the entrypoint; it also
/// self-resolves via `$ORIGIN/../lib`). One `ldd` run per binary keeps the parse
/// trivial. Apptainer is skipped here (its `exec` bypasses the runscript, so
/// `activate.d` never runs -> false "not found"); the skip lives with the probe so
/// no caller can forget it.
pub(crate) fn probe_extras_container(
    engine: ContainerEngine,
    ec: &EnvironmentConfig,
    data_dir: &Path,
) -> Vec<ExtraLoadability> {
    if matches!(engine, ContainerEngine::Apptainer) {
        return Vec::new();
    }
    let image = ec.active_image();
    let pixi_dir = data_dir.join("pixi");
    let container_prefix = format!("{}/.pixi/envs/default", crate::paths::CONTAINER_PIXI_DIR);
    let bind_mounts = vec![(
        pixi_dir.to_string_lossy().to_string(),
        crate::paths::CONTAINER_PIXI_DIR.to_string(),
    )];
    let volumes = vec![(
        crate::paths::prefix_volume(data_dir),
        format!("{}/.pixi", crate::paths::CONTAINER_PIXI_DIR),
    )];
    let suffix = crate::selinux::volume_suffix(crate::selinux::detect_selinux());
    let platform = ec.oci_arch().ok().flatten();
    probe_extras(&morloc_deps::abi::meta_dir(&pixi_dir), &ec.conda_packages, |rel| {
        let in_container = format!("{container_prefix}/{rel}");
        let cfg = RunConfig {
            command: Some(vec!["ldd".to_string(), in_container]),
            bind_mounts: bind_mounts.clone(),
            volumes: volumes.clone(),
            selinux_suffix: suffix.to_string(),
            platform,
            ..RunConfig::new(image)
        };
        let (status, stdout, _) = container_run_quiet(engine, &cfg).ok()?;
        (status.success() || !stdout.is_empty()).then_some(stdout)
    })
}

/// The shared diagnosis clause for an extra whose binaries have unresolved shared
/// libraries -- the common half of the doctor warning and the provision-time
/// warning, which each append their own context-specific advice. One home so the
/// wording cannot drift between the two sites.
fn unresolved_extra_diagnosis(f: &ExtraLoadability) -> String {
    format!(
        "conda extra `{}` has unresolved shared libraries ({}) -- the installed \
         package build is likely broken or mismatched",
        f.name,
        f.unresolved.join("; ")
    )
}

/// Emit a doctor pass/warn line for one probed extra.
fn report_extra_loadability(c: &mut Counts, f: &ExtraLoadability) {
    if f.unresolved.is_empty() {
        c.pass(&format!("conda extra `{}` loads its shared libraries", f.name));
    } else {
        c.warn(&format!(
            "{}; pin a known-good version in conda-requirements and re-provision",
            unresolved_extra_diagnosis(f)
        ));
    }
}

/// Doctor loadability check (native): probe each requested conda extra and report a
/// pass/warn line. A WARNING (not an error) so a broken extra is legible without
/// failing the whole health check.
fn check_extra_loadability(
    c: &mut Counts,
    ec: &EnvironmentConfig,
    pixi_dir: &Path,
    rt: &NativeRuntime,
) {
    if ec.conda_packages.is_empty() {
        return;
    }
    for f in probe_extras_native(ec, pixi_dir, rt) {
        report_extra_loadability(c, &f);
    }
}

/// Doctor loadability check (container).
fn check_extra_loadability_container(
    c: &mut Counts,
    engine: ContainerEngine,
    ec: &EnvironmentConfig,
    data_dir: &Path,
) {
    if ec.conda_packages.is_empty() {
        return;
    }
    for f in probe_extras_container(engine, ec, data_dir) {
        report_extra_loadability(c, &f);
    }
}

/// Provision-time (`mim new`/`modify`) loadability warning: after an env with conda
/// extras is materialized, `ldd`-probe each requested extra and warn LOUDLY on stderr
/// for any with unresolved libraries -- so a broken package (the nvim/libunibilium
/// class) is surfaced the moment it lands, not discovered later by opening a file.
/// Best-effort: reuses the doctor probes, never fails the command, never prints for a
/// healthy or unprobeable extra. Apptainer and un-materialized native envs are skipped.
pub(crate) fn warn_unloadable_extras(scope: Scope, env_name: &str, ec: &EnvironmentConfig) {
    if ec.conda_packages.is_empty() {
        return;
    }
    let data_dir = cfg::env_data_dir(scope, env_name);
    let findings = if ec.backend.is_native() {
        let Ok(rt) = cfg::read_native_runtime(scope, env_name) else {
            return;
        };
        probe_extras_native(ec, &data_dir.join("pixi"), &rt)
    } else if let Some(engine) = ec.backend.container_engine() {
        // Apptainer is a no-op probe (handled inside probe_extras_container).
        probe_extras_container(engine, ec, &data_dir)
    } else {
        return;
    };
    for f in findings.iter().filter(|f| !f.unresolved.is_empty()) {
        eprintln!(
            "Warning: {}. Pin a known-good version in conda-requirements and \
             re-provision, or run `mim doctor --deep`.",
            unresolved_extra_diagnosis(f)
        );
    }
}

/// Consistency of the two records of an env's conda extras: the config
/// (`ec.conda_packages`, the manager's input) and the requirements store
/// (`extras.json`, what the in-env agent solves from). They are primed together, so
/// drift means a partial/failed `mim modify` left them out of sync -- the in-env
/// solve would then use a different extra set than `mim info` shows. Host-side and
/// backend-independent. A tripwire for the invariant Phase 4 will make structural.
fn check_extras_store_consistency(c: &mut Counts, ec: &EnvironmentConfig, data_dir: &Path) {
    let mut stored = morloc_deps::envstore::EnvContext::new(data_dir)
        .read_conda_extras()
        .unwrap_or_default();
    let mut config = ec.conda_packages.clone();
    config.sort();
    config.dedup();
    stored.sort();
    stored.dedup();
    if config == stored {
        return; // in sync (including both empty) -- nothing to report
    }
    c.warn(&format!(
        "conda extras out of sync: config=[{}] vs requirements store=[{}] -- a partial \
         `mim modify` left them divergent; re-run `mim modify --conda-packages-file <file>` \
         to resync",
        config.join(", "),
        stored.join(", "),
    ));
}

/// Version staleness: the morloc/manager/agent this env resolves vs what it was
/// built with. Catches a stale compiler/manager/agent after an update, or a
/// shadowing binary on PATH.
fn check_staleness(c: &mut Counts, ec: &EnvironmentConfig, rt: &NativeRuntime) {
    let running = env!("CARGO_PKG_VERSION");
    let runtime_dir = runtime_dir_from_activation(&rt.activation_env);
    let stamp_raw = runtime_dir.as_deref().and_then(runtime_store_version);
    let stamp_ver = stamp_raw.as_deref().and_then(|s| s.parse::<Version>().ok());

    // The morloc resolved under activation vs the store stamp.
    if let Some(want) = &stamp_ver {
        match run_with_activation(rt, "morloc", &["--version"]) {
            Some(out) if out.status.success() => match parse_version_output(&out.stdout) {
                Some(got) if &got == want => {
                    c.pass(&format!("morloc compiler matches the env runtime ({})", got.show()))
                }
                Some(got) => c.fail(&format!(
                    "on-PATH morloc is {} but this env's runtime is {} -- a different morloc is shadowing it; re-run: mim update",
                    got.show(),
                    want.show()
                )),
                None => c.warn("could not parse `morloc --version` output"),
            },
            _ => c.warn("could not run `morloc --version` under the env activation"),
        }
    }

    // Recorded env version vs the store stamp.
    match (&ec.morloc_version, &stamp_ver) {
        (Some(rec), Some(store)) if rec == store => {
            c.pass(&format!("recorded env version matches the runtime store ({})", rec.show()))
        }
        (Some(rec), Some(store)) => c.fail(&format!(
            "env records morloc {} but the runtime store is {} -- re-run: mim update",
            rec.show(),
            store.show()
        )),
        (None, _) => c.warn(
            "materialized env has no recorded morloc version -- re-run: mim update",
        ),
        (Some(_), None) => {}
    }

    // The manager that materialized the env vs the running manager.
    match &rt.manager_version {
        Some(v) if v == running => {
            c.pass(&format!("environment materialized by this mim ({running})"))
        }
        Some(v) => c.warn(&format!(
            "env materialized by mim {v}, running {running} -- re-run: mim update if tooling misbehaves"
        )),
        None => {}
    }

    // The dependency agent mim runs for a managed `morloc make` (`mim sync ...`).
    // Natively the build hook is the running mim itself, so the agent is coherent
    // with the manager by construction -- unless MORLOC_MIM_ENV overrides it, in
    // which case check that override resolves and report its version.
    match std::env::var("MORLOC_MIM_ENV") {
        Ok(p) if !p.is_empty() => {
            let agent = std::path::PathBuf::from(&p);
            if !agent.is_file() {
                c.fail(&format!(
                    "MORLOC_MIM_ENV is set to {p}, but that is not a file -- `morloc make` cannot provision deps"
                ));
            } else {
                match run_with_activation(rt, &agent, &["--version"]) {
                    Some(out) if out.status.success() => {
                        let s = String::from_utf8_lossy(&out.stdout);
                        let tok = s.split_whitespace().last().unwrap_or("").trim();
                        if tok == running {
                            c.pass(&format!("dependency agent (MORLOC_MIM_ENV override) matches the manager ({running})"));
                        } else {
                            c.warn(&format!(
                                "MORLOC_MIM_ENV override is {tok} but the manager is {running} -- dependency provisioning may misbehave"
                            ));
                        }
                    }
                    _ => c.skip("MORLOC_MIM_ENV override version not reported"),
                }
            }
        }
        _ => c.pass("dependency agent is built into mim (coherent by construction)"),
    }
}

/// Dependency-world consistency: is the solved world in step with the declared
/// requirements? A stale lock means pools import packages that are not installed
/// -- a runtime ImportError with no build error.
fn check_dep_world(c: &mut Counts, pixi_dir: &Path) {
    // Presence only -- deliberately NO mtime comparison. pixi leaves pixi.lock
    // untouched on an unchanged solve while `update` still rewrites pixi.toml, so
    // lock-vs-toml false-positives; and a hand-driven `pixi add` makes pixi.toml
    // newer than the marker without anything being wrong. The robust, quiet
    // signals are just: is there a solved world, and did a materialize complete.
    if pixi_dir.join("pixi.lock").is_file() {
        c.pass("environment is solved (pixi.lock present)");
    } else {
        c.warn("no pixi.lock -- environment not solved (re-run: mim update)");
    }
    if !pixi_dir.join("materialized.toml").is_file() {
        c.warn(
            "no materialization marker -- the last solve may not have completed; re-run: mim update",
        );
    }
}

/// State hygiene: the data dir is writable (build/serve/freeze all write), and
/// no shared-memory segments leaked from a prior crash.
/// `administers`: whether the caller may change the environment (ENV-10); a
/// user of a system environment runs in it without writing its data dir.
fn check_state(c: &mut Counts, data_dir: &Path, administers: bool) {
    // Only probe writability when the dir exists (its absence is reported by
    // check_data_dirs); otherwise the ENOENT would read as a permissions issue.
    if administers && data_dir.is_dir() {
        let probe = data_dir.join(".doctor-write-probe");
        match fs::write(&probe, b"") {
            Ok(_) => {
                let _ = fs::remove_file(&probe);
                c.pass("environment data dir is writable");
            }
            Err(e) => c.fail(&format!(
                "environment data dir is not writable ({e}) -- serving/building will fail"
            )),
        }
    }
    // Leaked shared-memory segments. Segments are named `morloc-<pid>-...`; a
    // segment whose owner pid is still alive belongs to a RUNNING program or serve
    // and must NOT be flagged. Only segments whose owner is gone are true leaks
    // from a crash. (/dev/shm and /proc are both Linux; on other platforms the
    // read_dir simply fails and the scan is skipped.)
    if let Ok(entries) = fs::read_dir("/dev/shm") {
        let leaked = entries
            .flatten()
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                let rest = n.strip_prefix("morloc-").or_else(|| n.strip_prefix("morloc_"))?;
                // The owner pid is the leading numeric field of the suffix.
                let pid: i32 = rest
                    .split(|ch: char| !ch.is_ascii_digit())
                    .next()?
                    .parse()
                    .ok()?;
                Some(pid)
            })
            .filter(|&pid| !pid_alive(pid))
            .count();
        if leaked > 0 {
            c.warn(&format!(
                "{leaked} orphaned /dev/shm/morloc-* segment(s) from a dead process -- remove to reclaim memory"
            ));
        }
    }
}

/// Whether a pid is still running. `/dev/shm` and `/proc` are both Linux, and
/// this is only reached from the `/dev/shm` scan, so a `/proc/<pid>` probe is
/// sufficient and needs no extra dependency.
fn pid_alive(pid: i32) -> bool {
    pid > 0 && Path::new("/proc").join(pid.to_string()).exists()
}

/// Deep native check: each installed program launcher exists and is executable.
fn check_native_programs(c: &mut Counts, data_dir: &Path) {
    let bin = data_dir.join("bin");
    let reserved = ["morloc-nexus", "morloc", "mim"];
    let mut found = 0;
    if let Ok(entries) = fs::read_dir(&bin) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if reserved.contains(&name.as_str()) {
                continue;
            }
            found += 1;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let exec = fs::metadata(entry.path())
                    .map(|m| m.permissions().mode() & 0o111 != 0)
                    .unwrap_or(false);
                if exec {
                    c.pass(&format!("program '{name}' launcher is executable"));
                } else {
                    c.warn(&format!("program '{name}' launcher is not executable"));
                }
            }
        }
    }
    if found == 0 {
        c.skip("no programs installed yet (mim install <file>.loc)");
    }
}

// ======================================================================
// Individual checks
// ======================================================================

fn check_engine(c: &mut Counts, engine: ContainerEngine) {
    let exe = engine_executable(engine);
    // For Apptainer/Singularity there is no `info --format ...`; use
    // `--version` directly which prints something like
    // "apptainer version 1.3.4".
    let argv: Vec<&str> = match engine {
        ContainerEngine::Podman => vec!["info", "--format", "{{.Version.Version}}"],
        ContainerEngine::Docker => vec!["info", "--format", "{{.ServerVersion}}"],
        ContainerEngine::Apptainer => vec!["--version"],
    };
    let output = Command::new(exe).args(&argv).output();
    match output {
        Ok(o) if o.status.success() => {
            let ver = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if ver.is_empty() {
                c.pass(&format!("{exe} engine reachable"));
            } else {
                c.pass(&format!("{exe} engine reachable ({ver})"));
            }
        }
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            if err.contains("permission denied") || err.contains("Permission denied") {
                c.fail(&format!("{exe} permission denied -- add user to {exe} group?"));
            } else {
                c.fail(&format!("{exe} not reachable: {err}"));
            }
        }
        Err(e) => {
            c.fail(&format!("{exe} not found: {e}"));
        }
    }
}

/// Report the corporate CA bundle's state: silent when none is configured, a
/// pass when the source still matches what was built, and a warning when it is
/// missing or has drifted (the built environment keeps its baked certificates
/// until a rebuild).
fn check_cert_bundle(c: &mut Counts, ec: &EnvironmentConfig) {
    use crate::cert::DriftStatus::*;
    let bundle = ec.cert_bundle.as_deref().unwrap_or_default();
    match crate::cert::drift_status(ec) {
        NotConfigured => {}
        InSync => c.pass(&format!("Corporate CA bundle {bundle} matches the built environment")),
        SourceMissing(p) => c.warn(&format!(
            "Corporate CA bundle {p} is no longer readable; the environment keeps the \
             certificates it was built with"
        )),
        Drifted => c.warn(&format!(
            "Corporate CA bundle {bundle} changed since this environment was built\n       \
             Rebuild to apply it: mim modify --env {} --cert-bundle {bundle}",
            ec.name
        )),
    }
}

/// A configured host `$HOME` must still be a readable directory. Docker and
/// podman create a missing bind source as a root-owned empty dir, so a vanished
/// one would replace the user's files with a home they cannot write; `run`
/// refuses in that state, and this reports it with the two ways out.
fn check_mount_home(c: &mut Counts, ec: &EnvironmentConfig) {
    let Some(src) = ec.mount_home.as_deref() else {
        return;
    };
    if Path::new(src).is_dir() {
        c.pass(&format!(
            "Host home {src} is mounted as $HOME (kept when the environment is removed)"
        ));
    } else {
        c.fail(&format!(
            "Host home {src} is mounted as $HOME but is missing\n       \
             Restore that directory, or drop the mount: mim modify --env {} --no-mount-home",
            ec.name
        ));
    }
}

fn check_base_image(c: &mut Counts, engine: ContainerEngine, base_image: &str) {
    // For Apptainer the engine-side `image_exists_locally` call below is
    // skipped: ec.base_image is the human-readable OCI URI, while presence
    // is determined by the .sif file on disk (checked separately when
    // base_sif is recorded). check_built_image handles the .sif-path case.
    if matches!(engine, ContainerEngine::Apptainer) {
        c.pass(&format!("Base image {base_image} (apptainer; presence checked via .sif)"));
        return;
    }
    if image_exists_locally(engine, base_image) {
        c.pass(&format!("Base image {base_image}"));
    } else {
        c.fail(&format!(
            "Base image {base_image} not found locally\n       \
             Run: mim run -- morloc --version  (triggers pull)"
        ));
    }
}

fn check_built_image(c: &mut Counts, engine: ContainerEngine, ec: &EnvironmentConfig, scope: Scope, env_name: &str) {
    // Apptainer: check .sif files on disk rather than OCI image tags.
    if matches!(engine, ContainerEngine::Apptainer) {
        if let Some(ref sif) = ec.base_sif {
            if std::path::Path::new(sif).is_file() {
                c.pass(&format!("Base .sif {sif}"));
            } else {
                c.fail(&format!(
                    "Base .sif {sif} not found on disk\n       \
                     Run: mim update --env {env_name} --reinit to pull it again"
                ));
            }
        }
        if ec.singularity_def.is_some() || ec.dockerfile.is_some() {
            let recipe_kind = if ec.singularity_def.is_some() { ".def" } else { "Dockerfile" };
            match &ec.layered_sif {
                Some(sif) => {
                    if std::path::Path::new(sif).is_file() {
                        c.pass(&format!("Layered .sif {sif}"));
                    } else {
                        c.fail(&format!(
                            "Layered .sif {sif} not found on disk\n       \
                             Run: mim update"
                        ));
                    }
                }
                None => {
                    c.warn(&format!(
                        "{recipe_kind} configured but no layered .sif built yet\n       \
                         Run: mim update"
                    ));
                }
            }
        }
        return;
    }
    if ec.dockerfile.is_none() {
        return;
    }
    // Check if the Dockerfile file itself still exists
    let df_path = cfg::env_dockerfile_path(scope, env_name);
    if !df_path.exists() {
        c.warn(&format!(
            "Dockerfile configured but file is missing: {}\n       \
             Remove stale config or recreate the file, then run: mim update",
            df_path.display()
        ));
        return;
    }
    match &ec.built_image {
        Some(img) => {
            if image_exists_locally(engine, img) {
                c.pass(&format!("Built image {img}"));
            } else {
                c.fail(&format!(
                    "Built image {img} not found locally\n       \
                     Run: mim update"
                ));
            }
        }
        None => {
            c.warn("Dockerfile configured but no image built yet\n       \
                    Run: mim update");
        }
    }
}

/// The directories `morloc init` leaves behind: the runtime's under the
/// runtime prefix (`cfg::env_runtime_dir`), the state's under the data dir.
fn expected_data_dirs(ec: &EnvironmentConfig, data_dir: &Path) -> Vec<PathBuf> {
    let runtime = cfg::env_runtime_dir(ec, data_dir);
    let mut dirs: Vec<PathBuf> = ["lib", "bin", "opt"].iter().map(|d| runtime.join(d)).collect();
    dirs.extend(["fdb", "src/morloc/plane", "exe"].iter().map(|d| data_dir.join(d)));
    dirs
}

fn check_data_dirs(c: &mut Counts, ec: &EnvironmentConfig, data_dir: &Path) {
    let mut missing: Vec<String> = Vec::new();
    for dir in expected_data_dirs(ec, data_dir) {
        if !dir.is_dir() {
            let shown = dir.strip_prefix(data_dir).unwrap_or(&dir);
            missing.push(shown.display().to_string());
        }
    }
    if missing.is_empty() {
        c.pass("Data directories intact");
    } else {
        c.fail(&format!(
            "Missing directories: {}\n       \
             Run: mim run -- morloc init -f",
            missing.join(", ")
        ));
    }
}

/// Walk exe/ and other data subdirectories, warning about files unreadable
/// by the current user (which would cause freeze to fail).
fn check_file_readability(c: &mut Counts, ec: &EnvironmentConfig, data_dir: &Path) {
    let runtime = cfg::env_runtime_dir(ec, data_dir);
    let dirs_to_check = [data_dir.join("exe"), runtime.join("bin"), runtime.join("lib")];
    let mut unreadable: Vec<String> = Vec::new();
    for dir_path in &dirs_to_check {
        if dir_path.is_dir() {
            collect_unreadable(&dir_path, &mut unreadable);
        }
    }
    if unreadable.is_empty() {
        c.pass("All data files readable");
    } else {
        let shown: Vec<&str> = unreadable.iter().take(5).map(|s| s.as_str()).collect();
        let suffix = if unreadable.len() > 5 {
            format!(" (and {} more)", unreadable.len() - 5)
        } else {
            String::new()
        };
        c.fail(&format!(
            "Unreadable files (freeze will fail): {}{suffix}\n       \
             Fix with: chmod -R a+rX <data-dir>",
            shown.join(", ")
        ));
    }
}

fn collect_unreadable(dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        out.push(dir.display().to_string());
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_unreadable(&path, out);
        } else if fs::File::open(&path).is_err() {
            out.push(path.display().to_string());
        }
    }
}

/// The morloc version a program manifest is expected to have been built with. A
/// dev env's programs are built by the developer's source-built compiler, not by
/// `morloc_version` (its stdlib base), so comparing against the stdlib base would
/// false-warn on every program -- skip the version match for dev (return None).
fn expected_manifest_version(ec: &EnvironmentConfig) -> Option<&Version> {
    if ec.is_dev() {
        None
    } else {
        ec.morloc_version.as_ref()
    }
}

fn check_manifests(
    c: &mut Counts,
    data_dir: &Path,
    expected_version: Option<&Version>,
) {
    let exe_dir = data_dir.join("exe");
    if !exe_dir.is_dir() {
        c.warn("No exe/ directory found");
        return;
    }

    let entries = match fs::read_dir(&exe_dir) {
        Ok(e) => e,
        Err(e) => {
            c.fail(&format!("Cannot read exe/: {e}"));
            return;
        }
    };

    let mut found_any = false;
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let prog_name = entry.file_name().to_string_lossy().into_owned();
        // Installed layout: exe/<name>/<name>-build/manifest.json.
        let manifest_path = dir.join(format!("{}-build", prog_name)).join("manifest.json");
        if !manifest_path.is_file() {
            continue;
        }
        found_any = true;
        check_one_manifest(c, &manifest_path, &prog_name, expected_version);
    }

    if !found_any {
        c.warn("No program manifests found in exe/");
    }
}

fn check_one_manifest(
    c: &mut Counts,
    path: &Path,
    prog_name: &str,
    expected_version: Option<&Version>,
) {
    let content = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            c.fail(&format!("{prog_name} -- cannot read manifest: {e}"));
            return;
        }
    };

    let manifest: serde_json::Value = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(e) => {
            c.fail(&format!("{prog_name} -- invalid manifest JSON: {e}"));
            return;
        }
    };

    let mut issues: Vec<String> = Vec::new();

    // Check morloc_version
    let build_ver = manifest
        .get("build")
        .and_then(|b| b.get("morloc_version"))
        .and_then(|v| v.as_str());

    if let (Some(build_ver_str), Some(expected)) = (build_ver, expected_version) {
        let expected_str = expected.show();
        if build_ver_str != expected_str {
            issues.push(format!(
                "built with {build_ver_str}, expected {expected_str}"
            ));
        }
    }

    // The manifest is self-describing: its pools live in a sibling pools/
    // directory (pool exec paths are relative to the manifest's own dir).
    let manifest_dir = path.parent().unwrap_or_else(|| Path::new("."));
    if !manifest_dir.join("pools").is_dir() {
        issues.push("pools/ directory missing".to_string());
    }

    // Check pool files exist
    let pool_count = manifest
        .get("pools")
        .and_then(|p| p.as_array())
        .map(|a| a.len())
        .unwrap_or(0);

    if pool_count == 0 {
        issues.push("no pools defined".to_string());
    }

    if issues.is_empty() {
        let ver_str = build_ver.unwrap_or("unknown");
        c.pass(&format!(
            "{prog_name} -- built with {ver_str}, {pool_count} pools"
        ));
    } else {
        for issue in &issues {
            c.warn(&format!(
                "{prog_name} -- {issue}\n       \
                 Recompile: mim run -- morloc make --install"
            ));
        }
    }
}

fn check_morloc_version(c: &mut Counts, engine: ContainerEngine, ec: &EnvironmentConfig) {
    // A dev env's compiler is built by the developer from the source tree, so
    // mim does not track its version (the stdlib base is separate).
    // Report the mode + source; the compiler is the developer's to build/verify.
    if let Some(dev) = &ec.dev {
        let stdlib = ec.morloc_version.as_ref().map(|v| v.show()).unwrap_or_else(|| "?".to_string());
        c.pass(&format!(
            "dev: compiler built from source ({}), stdlib base {stdlib}",
            dev.source
        ));
        return;
    }
    let image = ec.active_image();
    match environment::detect_morloc_version(engine, image) {
        Ok(detected) => {
            if let Some(ref expected) = ec.morloc_version {
                if detected == *expected {
                    c.pass(&format!("morloc {} (matches config)", detected.show()));
                } else {
                    c.warn(&format!(
                        "morloc {} in container, config says {}",
                        detected.show(),
                        expected.show()
                    ));
                }
            } else {
                c.pass(&format!("morloc {} (no version in config to compare)", detected.show()));
            }
        }
        Err(e) => {
            c.fail(&format!("Cannot run morloc in container: {e}"));
        }
    }
}

fn check_programs_deep(
    c: &mut Counts,
    engine: ContainerEngine,
    verbose: bool,
    ec: &EnvironmentConfig,
    data_dir: &Path,
) {
    let image = ec.active_image();
    let state = crate::paths::CONTAINER_MORLOC_STATE;
    // The same mounts, env and entrypoint every other container process in the
    // environment gets. The runtime and the toolchain are mounts, not image
    // layers, so a smoke test without them has no nexus to run.
    let (bind_mounts, volumes) = crate::paths::base_mounts(&data_dir.to_string_lossy());
    let suffix = crate::selinux::volume_suffix(crate::selinux::detect_selinux());
    let platform = ec.oci_arch().ok().flatten();
    let run = |command: Vec<String>| {
        let mut cfg = crate::serve::env_run_config(
            image,
            command,
            bind_mounts.clone(),
            volumes.clone(),
            suffix,
        );
        cfg.platform = platform;
        if verbose {
            if let Ok(args) = crate::container::run_argv(engine, &cfg) {
                eprintln!("[mim] {} {}", engine_executable(engine), args.join(" "));
            }
        }
        container_run_quiet(engine, &cfg)
    };

    // The state mount is where every installed program lives; a container that
    // cannot read it (an unlabelled directory on an SELinux host, say) fails
    // every smoke test with a message about the program rather than the mount.
    let exe_in_container = format!("{state}/exe");
    let (status, _, stderr) = match run(vec!["test".to_string(), "-r".to_string(), exe_in_container]) {
        Ok(out) => out,
        Err(e) => {
            c.fail(&e.to_string());
            return;
        }
    };
    if !status.success() {
        let snippet: String = stderr.lines().take(3).collect::<Vec<_>>().join("\n       ");
        c.fail(&format!("Cannot read the state mount from the container: {snippet}"));
        return;
    }

    // The installed programs live in the host-side state dir, which is what
    // the container sees at MORLOC_STATE, so the list is read where it is.
    let exe_dir = data_dir.join("exe");
    let programs = crate::freeze::scan_programs(&exe_dir.to_string_lossy());
    let known: Vec<&str> = programs.iter().map(|p| p.name.as_str()).collect();
    if let Ok(entries) = fs::read_dir(&exe_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !known.contains(&name.as_str()) {
                c.warn(&format!(
                    "exe/{name} is not an installed program (no {name}-build/manifest.json)"
                ));
            }
        }
    }
    if programs.is_empty() {
        c.warn("No programs installed in the environment");
        return;
    }

    if !c.json_mode {
        println!("Running smoke tests for {} programs...", programs.len());
    }
    for prog in &programs {
        let exe_path = format!("{}/bin/{}", crate::paths::CONTAINER_MORLOC_HOME, prog.name);
        let (status, _, stderr) = match run(vec![exe_path, "--help".to_string()]) {
            Ok(out) => out,
            Err(e) => {
                c.fail(&e.to_string());
                return;
            }
        };
        if status.success() {
            c.pass(&format!("{} -- smoke test passed", prog.name));
        } else {
            let snippet: String = stderr.lines().take(3).collect::<Vec<_>>().join("\n       ");
            c.fail(&format!("{} -- smoke test failed: {snippet}", prog.name));
        }
    }
}

// ======================================================================
// SLURM-bridge prerequisites
// ======================================================================

/// Checks for a containerized SLURM dispatch workflow. Verifies the
/// host-side prerequisites that `mim run --slurm-bridge`
/// will rely on: cluster client tools, codegen toggle in the build
/// config, env image resolvability, NFS-shared mim binary
/// path, and a writable runtime dir for the bridge UDS.
fn check_slurm_prereqs(c: &mut Counts, engine: ContainerEngine, ec: &EnvironmentConfig, scope: Scope, env_name: &str) {
    fn which(name: &str) -> bool {
        Command::new(name).arg("--version").output().is_ok()
    }

    // 1. sbatch on PATH.
    if which("sbatch") {
        c.pass("sbatch on host PATH");
    } else {
        c.fail("sbatch not on host PATH (install slurm-client or load the slurm module)");
    }

    // 2. sacct on PATH.
    if which("sacct") {
        c.pass("sacct on host PATH");
    } else {
        c.fail("sacct not on host PATH (install slurm-client or load the slurm module)");
    }

    // 3. build.yaml has slurm-support: true.
    let build_yaml = cfg::config_dir(Scope::Local).join("build.yaml");
    match fs::read_to_string(&build_yaml) {
        Ok(content) => {
            // Lightweight grep; a YAML parse here would duplicate
            // Config.hs's logic for a one-line key.
            if content.lines().any(|l| {
                let t = l.trim();
                t == "slurm-support: true" || t == "slurm-support:true"
            }) {
                c.pass(&format!("{} has slurm-support: true", build_yaml.display()));
            } else {
                c.fail(&format!(
                    "{} missing `slurm-support: true` (run `mim run -- morloc init -f --slurm`)",
                    build_yaml.display()
                ));
            }
        }
        Err(_) => {
            c.fail(&format!(
                "{} does not exist; run `mim run -- morloc init -f --slurm`",
                build_yaml.display()
            ));
        }
    }

    // 4. Env image is resolvable.
    let image = ec.active_image();
    if image.is_empty() {
        c.fail("env has no resolvable image (run `mim update`)");
    } else {
        c.pass(&format!("env image: {}", image));
    }

    // 5. Engine softly recommended to be Apptainer.
    if engine != ContainerEngine::Apptainer {
        c.warn(&format!(
            "engine is {:?}; non-Apptainer engines require image distribution to every compute node (registry pull or pre-populated store)",
            engine
        ));
    } else {
        c.pass("engine is Apptainer (image is a shared-FS file)");
    }

    // 6. mim binary path looks NFS-mirrorable. Heuristic:
    //    must live under $HOME (the typical NFS-shared root).
    match (std::env::current_exe(), dirs::home_dir()) {
        (Ok(exe), Some(home)) => {
            if exe.starts_with(&home) {
                c.pass(&format!(
                    "mim binary is under $HOME ({})",
                    exe.display()
                ));
            } else {
                c.warn(&format!(
                    "mim binary at {} is not under $HOME; compute nodes may not be able to exec the same absolute path. Install under ~/.local/bin or another NFS-shared location.",
                    exe.display()
                ));
            }
        }
        _ => {
            c.warn("could not resolve mim's own absolute path; --slurm-bridge may fail to compose a working sbatch wrap");
        }
    }

    // 6b. The env config must be resolvable at the SAME path on every compute
    //     node. The wrap pins `run --env <name>`, so each worker re-reads this
    //     env's config; if it lives outside the NFS-shared $HOME (e.g. a
    //     system-scope env under /etc/morloc), workers may not find it.
    let env_cfg = cfg::env_config_path(scope, env_name);
    match dirs::home_dir() {
        Some(home) if env_cfg.starts_with(&home) => {
            c.pass(&format!("env config is under $HOME ({})", env_cfg.display()));
        }
        Some(_) => {
            c.warn(&format!(
                "env '{env_name}' config at {} is not under $HOME; compute nodes may not resolve `--env {env_name}`. Use a local (per-user) env on NFS-shared $HOME for the SLURM bridge.",
                env_cfg.display()
            ));
        }
        None => {
            c.warn("could not resolve $HOME to check the env config is NFS-mirrorable for compute nodes");
        }
    }

    // 7. Bridge UDS dir is writable.
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/tmp".to_string());
    let probe = std::path::PathBuf::from(&runtime_dir).join(".morloc-doctor-probe");
    match fs::write(&probe, b"") {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            c.pass(&format!("bridge UDS dir writable: {}", runtime_dir));
        }
        Err(e) => {
            c.fail(&format!(
                "bridge UDS dir {} not writable ({}); set XDG_RUNTIME_DIR or fix /tmp",
                runtime_dir, e
            ));
        }
    }
}

#[cfg(test)]
mod mount_home_tests {
    use super::*;

    /// ENV-10, ENV-11: a user of a system environment, who may not change it,
    /// is not told its read-only data dir is a failure.
    #[test]
    fn a_read_only_data_dir_fails_only_whoever_administers_it() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        fs::set_permissions(d.path(), fs::Permissions::from_mode(0o555)).unwrap();
        if fs::write(d.path().join("probe"), b"").is_ok() {
            return; // running as root: nothing is read-only
        }
        let mut user = Counts::new(true);
        check_state(&mut user, d.path(), false);
        assert_eq!(user.fail, 0);
        let mut admin = Counts::new(true);
        check_state(&mut admin, d.path(), true);
        assert_eq!(admin.fail, 1);
        fs::set_permissions(d.path(), fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A stamp carries its asset digests after the version line.
    #[test]
    fn the_runtime_version_is_the_stamps_first_line() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join(".provisioned"), "0.98.3\nmorloc-linux aa\nsrc.tar.gz cc\n").unwrap();
        assert_eq!(runtime_store_version(d.path()).as_deref(), Some("0.98.3"));
    }

    /// The way out of a vanished host home is `--no-mount-home`; every value
    /// given to `--mount-home` is a path, so advising a word would create and
    /// mount a directory of that name.
    #[test]
    fn missing_host_home_advises_no_mount_home() {
        let tmp = tempfile::tempdir().unwrap();
        let gone = tmp.path().join("vanished").to_string_lossy().into_owned();
        let mut ec = EnvironmentConfig::new_backend(
            "e".to_string(),
            Backend::Container(ContainerEngine::Podman),
            "ubuntu:24.04".to_string(),
            None,
            None,
            Vec::new(),
            Vec::new(),
        );
        ec.mount_home = Some(gone);
        let mut c = Counts::new(true);
        check_mount_home(&mut c, &ec);
        assert_eq!(c.fail, 1);
        let msg = &c.checks[0].message;
        assert!(msg.contains("mim modify --env e --no-mount-home"), "{msg}");
        assert!(!msg.contains("--mount-home none"), "{msg}");
    }

    /// ENV-11: a container env keeps its runtime under `runtime/`, so a
    /// healthy container layout passes the data-directory check.
    #[test]
    fn container_data_dirs_are_checked_under_the_runtime_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path();
        for d in ["runtime/lib", "runtime/bin", "runtime/opt", "fdb", "src/morloc/plane", "exe"] {
            fs::create_dir_all(data.join(d)).unwrap();
        }
        let ec = EnvironmentConfig::new_backend(
            "e".to_string(),
            Backend::Container(ContainerEngine::Podman),
            "ubuntu:24.04".to_string(),
            None,
            None,
            Vec::new(),
            Vec::new(),
        );
        let mut c = Counts::new(true);
        check_data_dirs(&mut c, &ec, data);
        assert_eq!((c.ok, c.fail), (1, 0), "{:?}", c.checks.iter().map(|k| &k.message).collect::<Vec<_>>());
    }
}

#[cfg(test)]
mod native_health_tests {
    use super::*;

    fn rt_with(env: &[(&str, &str)]) -> NativeRuntime {
        NativeRuntime {
            activation_env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            manager_version: None,
            morloc_bin: None,
            fhs_wrapper: None,
            stale_capture: false,
        }
    }

    #[test]
    fn activation_completeness_flags_missing_ar() {
        // All compiler vars present (no CONDA_PREFIX -> tool-existence sub-check
        // is skipped) -> no failure.
        let full = rt_with(&[
            ("CC", "x-gcc"),
            ("CXX", "x-g++"),
            ("AR", "x-ar"),
            ("RANLIB", "x-ranlib"),
        ]);
        let mut c = Counts::new(true);
        check_activation_toolchain(&mut c, &full);
        assert_eq!(c.fail, 0, "all compiler vars present -> no failure");

        // A captured activation that dropped $AR must FAIL.
        let no_ar = rt_with(&[("CC", "x-gcc"), ("CXX", "x-g++"), ("RANLIB", "x-ranlib")]);
        let mut c2 = Counts::new(true);
        check_activation_toolchain(&mut c2, &no_ar);
        assert!(c2.fail >= 1, "missing $AR must fail");
    }

    #[test]
    fn runtime_artifacts_inventory_names_missing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("include/mlccpptypes")).unwrap();
        std::fs::create_dir_all(root.join("lib")).unwrap();
        std::fs::write(root.join("include/mlccpptypes/x.hpp"), "").unwrap();
        std::fs::write(root.join("lib/libcppmorloc.a"), "").unwrap();
        std::fs::write(root.join("include/cppmorloc.hpp"), "").unwrap();

        // Complete cpp stack (cpp is always checked) -> pass.
        let mut c = Counts::new(true);
        check_runtime_artifacts(&mut c, root, &[]);
        assert_eq!(c.fail, 0, "complete cpp stack passes");

        // Remove one artifact -> the stack fails and names it.
        std::fs::remove_file(root.join("lib/libcppmorloc.a")).unwrap();
        let mut c2 = Counts::new(true);
        check_runtime_artifacts(&mut c2, root, &[]);
        assert_eq!(c2.fail, 1, "missing cpp artifact fails");
    }

    /// Rust readiness is the runtime source `morloc init` persists at
    /// `$MORLOC_HOME/runtime`.
    #[test]
    fn rust_is_ready_when_the_persisted_runtime_source_is_present() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("include/mlccpptypes")).unwrap();
        std::fs::create_dir_all(root.join("lib")).unwrap();
        std::fs::create_dir_all(root.join("runtime")).unwrap();
        std::fs::write(root.join("include/mlccpptypes/x.hpp"), "").unwrap();
        std::fs::write(root.join("lib/libcppmorloc.a"), "").unwrap();
        std::fs::write(root.join("include/cppmorloc.hpp"), "").unwrap();
        std::fs::write(root.join("runtime/Cargo.toml"), "").unwrap();

        let mut c = Counts::new(true);
        check_runtime_artifacts(&mut c, root, &["rust".to_string()]);
        assert_eq!(c.fail, 0, "{:?}", c.checks.iter().map(|k| &k.message).collect::<Vec<_>>());
    }

    #[test]
    fn detect_languages_reads_fresh_lock() {
        let dir = tempfile::tempdir().unwrap();
        let pixi = dir.path();
        // No pixi.toml -> fresh = lock present. Single platform -> the
        // sole-platform fallback resolves regardless of the host arch.
        let lock = "environments:\n  default:\n    packages:\n      linux-64:\n      \
                    - conda: https://conda.anaconda.org/conda-forge/linux-64/python-3.12.4-h0_0.conda\n      \
                    - conda: https://conda.anaconda.org/conda-forge/linux-64/rust-1.83.0-h0_0.conda\n";
        std::fs::write(pixi.join("pixi.lock"), lock).unwrap();
        let (langs, fresh) = detect_languages(pixi);
        assert!(fresh);
        assert!(langs.contains(&"python".to_string()));
        assert!(langs.contains(&"rust".to_string()));
        assert!(!langs.contains(&"r".to_string()));
    }
}
