//! What an environment needs: the compiler's lang-support, the languages
//! pinned with `--lang`, and the requirements those resolve to.

use std::process::Command;

use crate::error::{ManagerError, Result};
use crate::types::*;
use crate::langsupport;
use crate::envspec;
use crate::arch;
use crate::provision;
use crate::container;
use crate::hostprobe;
use crate::envagent;
use crate::constraint;
use crate::pixi;
use crate::envstore;
use crate::runtime_source::local_version_tag;


/// morloc's language-support table, in preference order: `$MORLOC_LANG_SUPPORT`
/// (a JSON file, for pinning); a table already cached in the provisioned runtime;
/// else, emit it from the compiler and cache it. `engine` is the container engine
/// when building an image, so the
/// table can be generated inside a container on hosts that cannot run the glibc
/// compiler natively (NixOS/musl) -- no manual file shuttling required.
pub(crate) fn load_lang_support(
    runtime_dir: &std::path::Path,
    container: Option<arch::ContainerTarget>,
    base_image: &str,
) -> Result<langsupport::LangSupport> {
    if let Ok(path) = std::env::var("MORLOC_LANG_SUPPORT") {
        if !path.is_empty() {
            let text = std::fs::read_to_string(&path).map_err(|e| {
                ManagerError::EnvError(format!("cannot read MORLOC_LANG_SUPPORT {path}: {e}"))
            })?;
            return langsupport::LangSupport::from_json(&text).map_err(Into::into);
        }
    }
    let table = runtime_dir.join(provision::LANG_SUPPORT_FILE);
    if table.is_file() {
        let text = std::fs::read_to_string(&table).map_err(|e| {
            ManagerError::EnvError(format!("cannot read {}: {e}", table.display()))
        })?;
        return langsupport::LangSupport::from_json(&text).map_err(Into::into);
    }
    // No table on disk: emit it from the compiler (the table is baked into the
    // compiler at build time) and cache it next to the runtime so later runs skip
    // regeneration.
    let morloc_bin = provision::runtime_morloc_bin(runtime_dir);
    let json = emit_lang_support(&morloc_bin, container, base_image)?;
    let _ = std::fs::write(&table, &json);
    langsupport::LangSupport::from_json(&json).map_err(Into::into)
}

/// Emit morloc's language-support JSON by running the compiler. Tries the host
/// first (always right for native + glibc hosts); if the compiler cannot execute
/// there and a container engine is available, runs the SAME compiler inside the
/// engine's base image -- where it is guaranteed to run, being the binary baked
/// into the image being built. This is what makes `--engine podman` dev builds
/// work on hosts that cannot run the glibc compiler, with no manual step, and
/// what runs a foreign-architecture compiler at all (the container is started
/// at the image's platform, so the binary executes under the engine's emulation).
fn emit_lang_support(
    morloc_bin: &std::path::Path,
    container: Option<arch::ContainerTarget>,
    base_image: &str,
) -> Result<String> {
    if let Ok(out) = Command::new(morloc_bin).arg("lang-support").output() {
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
        }
    }
    if let Some(target) = container {
        return emit_lang_support_in_container(morloc_bin, target, base_image);
    }
    Err(ManagerError::EnvError(
        "could not obtain the language-support table: the provisioned compiler could \
         not run on this host and no container engine is available to run it. Set \
         MORLOC_LANG_SUPPORT to a lang-support JSON file, or use a container backend \
         (--engine podman/docker) so the table is generated in a container."
            .to_string(),
    ))
}

/// Run the staged compiler inside the engine's base image to emit the language-
/// support table, for hosts that cannot execute it directly. The compiler is a
/// dynamic glibc binary, so its two runtime libs (libgmp, libz) are installed
/// into the slim base first; its directory is mounted read-only.
fn emit_lang_support_in_container(
    morloc_bin: &std::path::Path,
    target: arch::ContainerTarget,
    base_image: &str,
) -> Result<String> {
    let engine = target.engine;
    if matches!(engine, ContainerEngine::Apptainer) {
        return Err(ManagerError::EnvError(
            "cannot generate the language-support table under apptainer; set \
             MORLOC_LANG_SUPPORT to a lang-support JSON file"
                .to_string(),
        ));
    }
    // Resolve the real compiler file (dev symlinks runtimes/dev/morloc -> the
    // local build) and mount its directory read-only into the container.
    let real = std::fs::canonicalize(morloc_bin).map_err(|e| {
        ManagerError::EnvError(format!("cannot resolve {}: {e}", morloc_bin.display()))
    })?;
    let dir = real
        .parent()
        .ok_or_else(|| ManagerError::EnvError(format!("{} has no parent", real.display())))?;
    let file = real
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| ManagerError::EnvError(format!("{} has no file name", real.display())))?;
    // Best-effort apt (still works if the base already has the libs), then exec
    // the compiler so ONLY its lang-support JSON reaches stdout.
    // The GHC-linked compiler needs libgmp + libz, and commonly libffi, at
    // runtime; install them into the slim base before invoking it.
    let script = format!(
        "if command -v apt-get >/dev/null 2>&1; then \
           apt-get update -qq >/dev/null 2>&1 && \
           apt-get install -y -qq --no-install-recommends libgmp10 zlib1g libffi8 >/dev/null 2>&1; \
         fi; exec /morloc-src/{file} lang-support"
    );
    eprintln!(
        "Generating the language-support table in a {} container...",
        engine.name()
    );
    let cfg = container::RunConfig {
        bind_mounts: vec![(dir.display().to_string(), "/morloc-src:ro".to_string())],
        command: Some(vec!["sh".to_string(), "-c".to_string(), script]),
        platform: target.platform(),
        ..container::RunConfig::new(base_image)
    };
    let (status, stdout, stderr) = container::container_run_quiet(engine, &cfg)?;
    if !status.success() {
        return Err(ManagerError::EnvError(format!(
            "generating the language-support table in a container failed:\n{stderr}"
        )));
    }
    Ok(stdout)
}

/// Materialize a native environment: solve its pixi toolchain, capture the
/// activation env-map, provision the morloc compiler + Rust source, run `morloc init` on
/// the host, and persist the native runtime record. `specs` is the union of the
/// installed programs' requirements (empty for a bare env).
/// Parse `--lang` values into (language, optional version pin) pairs. Accepts
/// repeated flags and comma-separated lists; each atom is `lang` or `lang@pin`
/// (e.g. `py`, `py@3.12`, `r@4.3`).
pub(crate) fn parse_lang_pins(lang: &[String]) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    for entry in lang {
        for atom in entry.split(',') {
            let atom = atom.trim();
            if atom.is_empty() {
                continue;
            }
            match atom.split_once('@') {
                Some((l, p)) => out.push((l.trim().to_string(), Some(p.trim().to_string()))),
                None => out.push((atom.to_string(), None)),
            }
        }
    }
    out
}

/// Resolve one `--lang` pin into a language requirement, intersecting the pin
/// with morloc's supported range for that language and erroring legibly (in
/// morloc's vocabulary) when they conflict -- before pixi is ever invoked.
fn resolve_lang_pin(
    lang: &str,
    pin: Option<&str>,
    morloc_version: &str,
    support: &langsupport::LangSupport,
) -> Result<envspec::LangReq> {
    let supported = support
        .languages
        .get(lang)
        .and_then(|e| e.runtime.as_ref())
        .map(|r| r.version.as_str())
        .unwrap_or("*");
    let spec = constraint::resolve_lang_version(
        lang,
        morloc_version,
        None,
        pin,
        supported,
        "Loosen the pin or use a different backend.",
    )?;
    let constraint = (spec != "*").then_some(spec);
    Ok(envspec::LangReq { lang: lang.to_string(), constraint, std: None })
}

/// The pinned languages provisioned by a container `install.sh` (not conda),
/// paired with the script content, in pin order. They contribute nothing to the
/// pixi solve; they are run in the OCI image build instead.
pub(crate) fn script_provisioned_langs(
    lang_pins: &[(String, Option<String>)],
    support: &langsupport::LangSupport,
) -> Vec<(String, String)> {
    lang_pins
        .iter()
        .filter_map(|(lang, _)| {
            support
                .languages
                .get(lang)
                .and_then(|e| e.install_script.as_ref())
                .map(|s| (lang.clone(), s.clone()))
        })
        .collect()
}

/// Reject script-provisioned languages on backends whose image build cannot run
/// the install script. OCI (docker/podman) is the only supported backend; native
/// and apptainer get an honest "not yet implemented" error.
pub(crate) fn reject_script_langs_off_oci(
    langs: &[(String, String)],
    engine: Option<ContainerEngine>,
) -> Result<()> {
    if matches!(engine, Some(e) if e.is_oci()) {
        return Ok(());
    }
    if let Some((lang, _)) = langs.first() {
        let backend = if engine.is_none() { "native" } else { "apptainer" };
        return Err(ManagerError::EnvError(format!(
            "language '{lang}' is provisioned by a container install script, which is only \
             supported on the docker/podman backends; provisioning it on the {backend} backend \
             is not yet implemented"
        )));
    }
    Ok(())
}


/// A provisioned runtime plus the structured requirement set for an
/// environment. Both backends share this "gather -> RequirementSet" step; they
/// differ only in what they do with it (native: render + solve on host;
/// container: render + lock + build an image). The requirement set is the
/// backend-neutral IR; the pixi manifest is rendered from it at the point of use.
pub(crate) struct ResolvedRequirements {
    /// The downloaded runtime store (`runtimes/<version>/<triple>/`); its `runtime/` subdir
    /// is `morloc init`'s MORLOC_RUNTIME_DIR.
    pub(crate) runtime_dir: std::path::PathBuf,
    /// The concrete morloc version provisioned.
    pub(crate) version: String,
    /// The provisioned morloc compiler (`runtime_dir/morloc`).
    pub(crate) morloc_bin: std::path::PathBuf,
    /// The union of `program_specs` and the `--lang` pins.
    pub(crate) specs: Vec<envspec::EnvSpec>,
    /// The `--lang` pin spec (a languages-only EnvSpec), when any pins were
    /// given. Persisted into the requirements store as the env's initialization
    /// row so the in-env `morloc-env` agent re-solves with the same pins the
    /// manager used (otherwise it would drop the pin and drift the toolchain).
    pub(crate) lang_spec: Option<envspec::EnvSpec>,
    /// The structured requirement set (backend-neutral IR).
    pub(crate) requirements: pixi::RequirementSet,
    /// Pinned script-provisioned languages (name, install.sh content) to run in
    /// the OCI image build. Empty on native/apptainer (rejected before here).
    pub(crate) lang_installs: Vec<(String, String)>,
    /// morloc's language-support table for the provisioned compiler: carries the
    /// supported interpreter windows the ABI-lock recorder consults so it never
    /// pins an interpreter morloc does not support.
    pub(crate) support: langsupport::LangSupport,
}

/// Provision the morloc runtime (download the compiler + Rust source; no host install),
/// then lower the environment's requirements to a pixi manifest. `--lang` pins
/// are validated against morloc's supported range here (a legible pin-time error
/// before pixi runs).
pub(crate) fn resolve_env_requirements(
    trust: &provision::Trust,
    scope: Scope,
    program_specs: &[envspec::EnvSpec],
    lang_pins: &[(String, Option<String>)],
    conda_packages: &[String],
    container: Option<arch::ContainerTarget>,
    requested_version: Option<&str>,
    local_runtime: Option<&std::path::Path>,
    base_image: &str,
) -> Result<ResolvedRequirements> {
    let (runtime_dir, version, morloc_bin, support) = if let Some(local) = local_runtime {
        // Local-runtime env: adopt the developer-assembled `{ morloc, runtime/ }` dir
        // in place of a downloaded release -- no manifest fetch, no download, no
        // contract-version gate (the local binary supplies the lang-support schema
        // directly, and libmorloc is built from the local source, so it is coherent
        // by construction).
        let morloc_bin = provision::runtime_morloc_bin(local);
        // Emit the lang-support table FRESH from the (possibly just-rebuilt) local
        // binary. Deliberately NOT via load_lang_support: that reads/writes a cached
        // table in the runtime dir, which for a borrowed local dir would both go
        // stale across rebuilds and write into a directory we do not own.
        // emit_lang_support runs the binary on the host, or -- for a container env
        // whose binary the host cannot exec (NixOS/musl) -- inside the engine's base
        // image, so the version below must come from the table it produces rather
        // than a separate host-only `--version` probe.
        let json = emit_lang_support(&morloc_bin, container, base_image)?;
        let support = langsupport::LangSupport::from_json(&json)?;
        let version = local_version_tag(&support.morloc_version, &morloc_bin)?;
        (local.to_path_buf(), version, morloc_bin, support)
    } else {
        // An explicit per-env version (from --morloc-version, or an env's recorded
        // version on update) wins; otherwise fall back to $MORLOC_RELEASE_TAG/latest.
        let tag = requested_version
            .map(|v| v.to_string())
            .unwrap_or_else(provision::resolve_release_tag);
        // The runtime triple follows the BUILD target, not the host: a container
        // backend builds and runs the compiler inside a Linux image of the env's
        // architecture, so on a macOS host it needs the Linux runtime, not the
        // (possibly unpublished) macOS one. Native builds on the host itself.
        let triple = match container {
            Some(t) => Some(t.arch.release_triple()),
            None => provision::host_release_triple(),
        }
        .ok_or_else(|| {
            ManagerError::BackendUnsupported(format!(
                "no prebuilt morloc runtime is published for this platform ({}/{}); \
                 use a container backend (--engine docker or podman)",
                std::env::consts::OS,
                std::env::consts::ARCH
            ))
        })?;
        let (runtime_dir, version) = provision::provision_runtime(trust, scope, &tag, triple).map_err(|e| {
            match (e, container) {
                (ManagerError::BackendUnsupported(m), None) => {
                    ManagerError::BackendUnsupported(format!("{m}; use a container backend"))
                }
                (e, _) => e,
            }
        })?;
        let morloc_bin = provision::runtime_morloc_bin(&runtime_dir);
        // `container` lets the table be generated in a container when the host
        // cannot run the compiler (native passes None; it runs on the host by
        // definition).
        let support = load_lang_support(&runtime_dir, container, base_image)?;
        (runtime_dir, version, morloc_bin, support)
    };

    // Script-provisioned languages (futhark) install via a container script, not
    // conda; reject them on non-OCI backends before the (doomed) solve/build.
    let lang_installs = script_provisioned_langs(lang_pins, &support);
    reject_script_langs_off_oci(&lang_installs, container.map(|t| t.engine))?;

    // A container build solves for the container's LINUX platform at the env's
    // architecture (the host may be macOS, whose osx-* platform the in-container
    // `pixi install` would reject, or a different CPU); native runs on the host,
    // so it uses the host platform.
    let platform = match container {
        Some(t) => t.arch.conda_platform(),
        None => hostprobe::probe_host().platform,
    };
    let (specs, lang_spec, requirements) =
        build_env_requirements(&version, &platform, program_specs, lang_pins, conda_packages, &support)?;

    Ok(ResolvedRequirements {
        runtime_dir,
        version,
        morloc_bin,
        specs,
        lang_spec,
        requirements,
        lang_installs,
        support,
    })
}

/// After a host-side solve of `pixi_dir`: the requirement set rebuilt with every
/// shim interpreter the solve pulled in that no spec declares (see
/// `abi::undeclared_shim_runtimes`) declared as a language, or `None` when the
/// solve pulled none. The caller re-renders and re-solves with the result, so the
/// interpreter lands inside morloc's supported window with the binder
/// dependencies `morloc init` needs to build its binding. Without this, a conda
/// extra that depends on python gives the prefix whatever python conda likes
/// best -- possibly one morloc cannot build against -- and a binding built for
/// it is stale the moment a program declaring python solves.
pub(crate) fn adopt_pulled_runtimes(
    pixi_dir: &std::path::Path,
    platform: &str,
    version: &str,
    support: &langsupport::LangSupport,
    specs: &[envspec::EnvSpec],
    program_specs: &[envspec::EnvSpec],
    lang_pins: &[(String, Option<String>)],
    conda_packages: &[String],
) -> Result<Option<(Vec<envspec::EnvSpec>, Option<envspec::EnvSpec>, pixi::RequirementSet)>> {
    let locked = pixi::locked_packages(pixi_dir, platform)?;
    let pulled = morloc_deps::abi::undeclared_shim_runtimes(&locked, specs, support);
    if pulled.is_empty() {
        return Ok(None);
    }
    eprintln!("{}", envstore::adoption_note(&pulled));
    let mut with_pulled = program_specs.to_vec();
    with_pulled.push(envstore::adopted_language_spec(&pulled, version));
    build_env_requirements(version, platform, &with_pulled, lang_pins, conda_packages, support)
        .map(Some)
}

/// Refuse to call a rebuild done while a binding under the runtime `home` does
/// not match an interpreter the prefix holds. `morloc init` skips a language it
/// cannot find inside the prefix with a warning and builds the rest, so a
/// materialize can succeed and still leave a python program to fail at start-up
/// with "No module named pymorloc"; this turns that into the rebuild's failure,
/// with the init output above it saying why.
///
/// IFC-10: `report` is the compiler's own `morloc init --check` output, when
/// the compiler offers it; then it alone decides, for the languages whose
/// interpreter the prefix holds.
pub(crate) fn check_runtime_bindings(
    name: &str,
    home: &std::path::Path,
    pixi_dir: &std::path::Path,
    report: Option<&str>,
) -> Result<()> {
    let parsed = report.and_then(|text| match envagent::parse_bindings_report(text) {
        Ok(r) => Some(r),
        Err(e) => {
            eprintln!("Warning: {e}; checking the bindings without the compiler");
            None
        }
    });
    if let Some(parsed) = parsed {
        let langs = morloc_deps::abi::prefix_shim_langs(&morloc_deps::abi::meta_dir(pixi_dir));
        let problems = parsed.problems(&langs);
        if problems.is_empty() {
            return Ok(());
        }
        return Err(ManagerError::EnvError(format!(
            "environment '{name}' was rebuilt, but morloc reports its runtime or language \
             bindings are not current:\n  {}\nThe `morloc init` output above says what \
             happened to the build. The runtime is at {}.",
            problems.join("\n  "),
            home.display()
        )));
    }
    let defects = morloc_deps::abi::shim_defects(home, &morloc_deps::abi::meta_dir(pixi_dir));
    if defects.is_empty() {
        return Ok(());
    }
    Err(ManagerError::EnvError(format!(
        "environment '{name}' was rebuilt, but its morloc language bindings do not match \
         the interpreters it holds:\n  {}\nThe `morloc init` output above says what \
         happened to the build. The runtime is at {}.",
        defects.iter().map(|d| d.to_string()).collect::<Vec<_>>().join("\n  "),
        home.display()
    )))
}

/// Fold the user's `--lang` pins into the program specs and solve the pixi
/// requirements for `platform` against `support`. Shared by the release
/// (`resolve_env_requirements`) and dev (`build_dev_container_image`) builders,
/// which differ only in where `version`/`platform`/`support` come from. Returns
/// the full spec list, the synthesized language spec (if any), and the solved set.
pub(crate) fn build_env_requirements(
    version: &str,
    platform: &str,
    program_specs: &[envspec::EnvSpec],
    lang_pins: &[(String, Option<String>)],
    conda_packages: &[String],
    support: &langsupport::LangSupport,
) -> Result<(Vec<envspec::EnvSpec>, Option<envspec::EnvSpec>, pixi::RequirementSet)> {
    let mut specs: Vec<envspec::EnvSpec> = program_specs.to_vec();
    let mut lang_spec = None;
    if !lang_pins.is_empty() {
        let mut langreqs = Vec::new();
        for (lang, pin) in lang_pins {
            langreqs.push(resolve_lang_pin(lang, pin.as_deref(), version, support)?);
        }
        let ls = envspec::EnvSpec::from_languages(version, langreqs);
        specs.push(ls.clone());
        lang_spec = Some(ls);
    }
    let channels = pixi::default_channels();
    // The ONE shared builder (resolve + fold user conda extras); the in-env agent
    // uses the same `pixi::build_requirement_set`, so the manager and agent cannot
    // diverge on how the declared world is assembled.
    let requirements = pixi::build_requirement_set(
        &pixi::PixiManifestInput {
            platform,
            channels: &channels,
            specs: &specs,
            lang_support: support,
        },
        conda_packages,
    )?;
    Ok((specs, lang_spec, requirements))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_lang_pins_splits_atoms_and_versions() {
        let pins = parse_lang_pins(&["py@3.12".to_string(), "cpp, r@4.3".to_string()]);
        assert_eq!(
            pins,
            vec![
                ("py".to_string(), Some("3.12".to_string())),
                ("cpp".to_string(), None),
                ("r".to_string(), Some("4.3".to_string())),
            ]
        );
        // Blank atoms are dropped.
        assert!(parse_lang_pins(&[" , ".to_string()]).is_empty());
    }

    fn lang_support_fixture() -> langsupport::LangSupport {
        const S: &str = r#"{"morloc_version":"0.0.0","toolchain":[],
          "languages":{
            "py":{"runtime":{"package":"python","version":">=3.10,<3.14","default":"3.12"},"requires":[]},
            "cpp":{"runtime":null,"requires":[]}
          }}"#;
        langsupport::LangSupport::from_json(S).unwrap()
    }

    #[test]
    fn resolve_lang_pin_clamps_to_supported_range() {
        let s = lang_support_fixture();
        // A minor pin intersects with morloc's supported range.
        let req = resolve_lang_pin("py", Some("3.12"), "0.0.0", &s).unwrap();
        assert_eq!(req.constraint.as_deref(), Some(">=3.12,<3.13"));
        // No pin yields the full supported range (so conda python is used).
        let req = resolve_lang_pin("py", None, "0.0.0", &s).unwrap();
        assert_eq!(req.constraint.as_deref(), Some(">=3.10,<3.14"));
        // A language with no runtime (cpp) carries no version constraint.
        let req = resolve_lang_pin("cpp", None, "0.0.0", &s).unwrap();
        assert!(req.constraint.is_none());
    }

    #[test]
    fn resolve_lang_pin_rejects_out_of_range() {
        let s = lang_support_fixture();
        // 3.20 is outside morloc's >=3.10,<3.14 support window.
        let err = resolve_lang_pin("py", Some("3.20"), "0.0.0", &s).unwrap_err();
        assert!(err.to_string().contains("no py version"), "{err}");
    }
}
