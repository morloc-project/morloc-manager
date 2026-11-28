//! Building a container environment's image from its requirements, and
//! installing its solved prefix.

use crate::config as cfg;
use crate::error::{ManagerError, Result};
use crate::types::*;
use crate::langsupport;
use crate::arch;
use crate::provision;
use crate::requirements::resolve_env_requirements;
use crate::paths::CONTAINER_BUILD_SUBDIR;
use crate::environment;
use crate::materialize::store::prime_requirements_store;
use crate::shellinit;
use crate::cert;
use crate::materialize::materialized_marker;
use crate::container;
use crate::requirements::adopt_pulled_runtimes;
use crate::dockerfile;
use crate::paths;
use crate::materialize::with_one_shot;
use crate::requirements::check_runtime_bindings;
use crate::materialize::store::record_abi_lock_or_warn;
use crate::materialize::is_populated;
use crate::envagent;
use crate::paths::base_mounts;
use crate::selinux::volume_suffix;
use crate::selinux::detect_selinux;
use crate::requirements::script_provisioned_langs;
use crate::requirements::reject_script_langs_off_oci;
use crate::requirements::build_env_requirements;
use crate::paths::DEV_BIN_SUBDIR;
use crate::materialize::store::dev_store_extras;
use crate::pixi;
use crate::envstore;
use crate::envspec;

/// A cheap identity for the provisioned compiler: its size + mtime, after
/// following the dev symlink to the real build. A `stack install` rebuild changes
/// the mtime, so this invalidates the solve/image cache when the compiler changes
/// even if the conda requirements did not. For a release the version-keyed store
/// keeps it stable across runs of the same version.
fn compiler_fingerprint(morloc_bin: &std::path::Path) -> String {
    match std::fs::canonicalize(morloc_bin).and_then(std::fs::metadata) {
        Ok(m) => {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            format!("{}:{}", m.len(), mtime)
        }
        Err(_) => "unknown".to_string(),
    }
}

/// The solve-cache key: the rendered pixi manifest plus the compiler identity.
/// Stored in a `materialized.toml` marker written only after a SUCCESSFUL
/// materialize, and compared on the next run; a change in either the conda
/// requirements OR the compiler forces a rebuild (so a dev compiler rebuild
/// refreshes the env without a manual image removal).
/// The system-packages fragment of a cache key. System packages live outside the
/// pixi manifest, so fold them in or an edit to them would not invalidate the
/// marker. Empty when none are declared, keeping the key byte-identical for such
/// envs (no spurious rebuild). Shared by the release and dev cache keys.
fn system_packages_key_fragment(system_packages: &[String]) -> String {
    if system_packages.is_empty() {
        String::new()
    } else {
        format!("# system-packages: {}\n", system_packages.join(" "))
    }
}

/// The persisted build-phase engine flags as a cache-key line, so an edited
/// `build:` section rebuilds the image on the next update. Empty when there
/// are none, so environments without a flag file keep their key.
fn build_flags_key_fragment(build_flags: &[String]) -> String {
    if build_flags.is_empty() {
        String::new()
    } else {
        format!("# build-flags: {}\n", build_flags.join(" "))
    }
}

/// The manager's materialize cache key. Keyed on the STRUCTURED requirement digest
/// (`pixi::requirement_digest`), not the rendered `pixi.toml` text, so it agrees with
/// the in-env agent's digest cache and is not perturbed by the cosmetic workspace
/// name or formatting. The compiler fingerprint and the (image-layer, non-pixi)
/// system packages ride alongside, so a rebuilt compiler or a changed apt list still
/// invalidates.
pub(crate) fn cache_key(world_digest: &str, morloc_bin: &std::path::Path, system_packages: &[String]) -> String {
    format!(
        "{world_digest}\n# morloc-compiler: {}\n{}",
        compiler_fingerprint(morloc_bin),
        system_packages_key_fragment(system_packages),
    )
}

/// Build a requirement-derived container image: render the env's pixi.toml
/// (shared with the native backend), lock it, stage the morloc runtime + a
/// generated Dockerfile into a build context, and build the image. Returns the
/// built image tag + the provisioned morloc version.
pub(crate) fn build_requirement_derived_image(
    lock: &envstore::EnvLock,
    scope: Scope,
    name: &str,
    target: arch::ContainerTarget,
    program_specs: &[envspec::EnvSpec],
    lang_pins: &[(String, Option<String>)],
    system_packages: &[String],
    conda_packages: &[String],
    requested_version: Option<&str>,
    local_runtime: Option<&std::path::Path>,
    base_image: &str,
    one_shot_flags: &[String],
) -> Result<(String, String)> {
    let arch::ContainerTarget { engine, arch } = target;
    // Unlike native, a container HAS a build layer, so host/vcpkg system deps are
    // not a hard blocker here -- they become build-extras (a later --system-packages
    // flag). native_blockers therefore does not apply to the container path.
    // Pass the target so the language-support table can be generated in a
    // container when the host cannot run the compiler (NixOS/musl, or a foreign
    // architecture).
    let trust = provision::Trust::for_env(scope, name);
    let mut req = resolve_env_requirements(
        &trust, scope, program_specs, lang_pins, conda_packages, Some(target), requested_version,
        local_runtime, base_image,
    )?;

    let env_dir = cfg::env_data_dir(scope, name);
    let context = env_dir.join(CONTAINER_BUILD_SUBDIR);
    let manifest = pixi::render_manifest(&req.requirements);
    let image_tag = environment::env_image_tag(scope, name);

    // Prime the requirements store unconditionally (like the native path), BEFORE
    // the cache-hit early return: the store reflects the env's config/inputs, so a
    // re-run with an unchanged manifest still refreshes it. Idempotent writes; the
    // single writer for both the toolchain pins and the conda extras.
    prime_requirements_store(lock, &env_dir, req.lang_spec.as_ref(), conda_packages)?;

    // Solve cache (mirrors the native path): skip the multi-minute solve + image
    // rebuild when the requirements AND the compiler are unchanged and the image
    // still exists. Compare against a success marker (the cache key = manifest +
    // compiler identity) written only after a good build (NOT the working
    // pixi.toml), so a failed build cannot poison the cache, and a rebuilt dev
    // compiler forces a fresh image without a manual `podman rmi`.
    // The persisted build flags ride the key (an edited `build:` section
    // rebuilds); the one-shot -x flags do not, or the next plain update would
    // rebuild again without them.
    let persisted_build_flags =
        cfg::read_flag_config(scope, name)?.materialize(Phase::Build, engine);
    let key = format!(
        "{}{}{}{}{}base:{base_image}\narch:{arch}\nmim-agent: {}\n",
        cache_key(&pixi::requirement_digest(&req.requirements), &req.morloc_bin, system_packages),
        lang_installs_key_fragment(&req.lang_installs),
        shellinit::editor_key_fragment(),
        cert::cache_fragment_for_env(scope, name),
        build_flags_key_fragment(&persisted_build_flags),
        provision::agent_identity(arch.release_triple())?,
    );
    let marker = materialized_marker(scope, name, false);
    let unchanged = std::fs::read_to_string(&marker)
        .map(|prev| prev == key)
        .unwrap_or(false);
    if unchanged && container::image_exists_locally(engine, &image_tag) {
        eprintln!("Environment image is up to date (requirements unchanged).");
        return Ok((image_tag, req.version));
    }

    // Pliable container: the pixi env and the morloc shims are NOT baked into the
    // image; they are materialized into host-mounted dirs (`<env_dir>/pixi` ->
    // /env, `<env_dir>/runtime` -> MORLOC_HOME) so an in-container `morloc make`
    // can mutate them in place. Render + lock the pixi env directly in the host
    // pixi dir (mounted at /env during materialize + every run).
    let pixi_host = env_dir.join("pixi");
    let home_host = env_dir.join("runtime");
    for d in [&pixi_host, &home_host] {
        std::fs::create_dir_all(d)
            .map_err(|e| ManagerError::EnvError(format!("cannot create {}: {e}", d.display())))?;
    }
    pixi::write_manifest(&pixi_host, &manifest)?;
    let pixi_bin = provision::provision_pixi(&trust, scope)?;
    // The host `pixi lock` runs on the host, so it uses the host bundle (corp +
    // public roots), exactly like the native path.
    let ssl_cert = cert::host_bundle_if_present(scope, name);
    eprintln!("Solving + locking the environment with pixi...");
    pixi::lock(&pixi_host, &pixi_bin, ssl_cert.as_deref())?;
    if let Some((specs, lang_spec, requirements)) = adopt_pulled_runtimes(
        &pixi_host, &arch.conda_platform(), &req.version, &req.support, &req.specs,
        program_specs, lang_pins, conda_packages,
    )? {
        req.specs = specs;
        req.lang_spec = lang_spec;
        req.requirements = requirements;
        pixi::write_manifest(&pixi_host, &pixi::render_manifest(&req.requirements))?;
        pixi::lock(&pixi_host, &pixi_bin, ssl_cert.as_deref())?;
    }

    // Build the env's image (base tools + pixi + the compiler/rust source). The
    // env-specific pixi solve + `morloc init` run in a container step below,
    // writing into the host mounts.
    eprintln!("Staging the morloc runtime into the build context...");
    // A container runs Linux at the env's architecture; the staged mim agent must
    // match that platform, not the host's (identical to the triple
    // `provision_runtime` used above).
    provision::stage_runtime(&trust, scope, arch.release_triple(), &req.runtime_dir, &context.join("runtime"))?;
    let lang_install_names = stage_lang_installs(&context, &req.lang_installs)?;
    stage_editor_files(&context)?;
    // Stage the corp CA into the build context (COPY-ed into the image and
    // trusted before any network build step).
    let cert_file = cert::stage_into_context(scope, name, &context)?;
    let extras = dockerfile::BuildExtras {
        system_packages: system_packages.to_vec(),
    };
    let df_text = dockerfile::generate_dockerfile(&dockerfile::DockerfileInput {
        base_image,
        pixi_version: provision::PIXI_VERSION,
        morloc_home: paths::CONTAINER_MORLOC_HOME,
        extras: &extras,
        lang_installs: &lang_install_names,
        dev: false,
        cert_file: cert_file.as_deref(),
    });
    persist_env_dockerfile(scope, name, &df_text);
    let df_path = context.join("Dockerfile");
    std::fs::write(&df_path, &df_text)
        .map_err(|e| ManagerError::EnvError(format!("cannot write {}: {e}", df_path.display())))?;

    eprintln!("Building the environment base image ({image_tag}) with {}...", engine.name());
    let cfg = crate::container::BuildConfig {
        dockerfile: df_path.to_string_lossy().to_string(),
        context: context.to_string_lossy().to_string(),
        tag: image_tag.clone(),
        build_args: Vec::new(),
        extra_flags: with_one_shot(persisted_build_flags, one_shot_flags),
        platform: target.platform(),
    };
    let status = crate::container::container_build_visible(engine, &cfg);
    if !status.success() {
        return Err(ManagerError::EngineError {
            engine,
            code: crate::container::exit_code_to_int(status),
            stderr: image_build_failure(arch, "requirement-derived base image build failed"),
        });
    }

    // Materialize: solve the pixi env + build the morloc shims INSIDE a container
    // (as the host UID via keep-id), writing into the host-mounted /env and
    // MORLOC_HOME -- prefix-correct because solved at their final runtime paths.
    eprintln!("Materializing the environment (pixi install + morloc init) in a container...");
    let asks = req.support.bindings_check >= 1;
    materialize_container_env(target, &image_tag, &env_dir, true, asks)?;
    let report = if asks {
        let file = env_dir.join(BINDINGS_CHECK_FILE);
        let text = std::fs::read_to_string(&file);
        let _ = std::fs::remove_file(&file);
        match text {
            Ok(text) => Some(text),
            Err(e) => {
                eprintln!(
                    "Warning: cannot read the binding check {}: {e}; checking the bindings without the compiler",
                    file.display()
                );
                None
            }
        }
    } else {
        None
    };
    check_runtime_bindings(name, &home_host, &pixi_host, report.as_deref())?;

    // Pin the interpreter minors the shims were just built against, read from the
    // now-solved conda prefix under the env's (host-mounted) pixi dir.
    record_abi_lock_or_warn(&env_dir, name, &req.version, &req.support);

    // Record the cache key (manifest + compiler identity) as successfully built +
    // materialized, written only now that both have succeeded.
    let _ = std::fs::write(&marker, &key);
    Ok((image_tag, req.version))
}

/// Write a documentation copy of the rendered Dockerfile next to the env config
/// (`mim info` surfaces its path) for reproducibility/debugging. Best-effort: a
/// failure never fails the build. Deliberately does NOT set
/// `EnvironmentConfig::dockerfile` -- that field marks a custom recipe consumed by
/// freeze/doctor, whereas this generated file references build-context paths
/// (`COPY runtime/` ...) that exist only during the build.
fn persist_env_dockerfile(scope: Scope, name: &str, df_text: &str) {
    let df_doc = cfg::env_dockerfile_path(scope, name);
    if let Some(parent) = df_doc.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&df_doc, df_text);
}

/// Retire a conda prefix that an older mim solved onto the host.
///
/// A container's prefix is an engine volume now, so a tree at the host path is a
/// previous layout's: nothing runs it, it holds several gigabytes, and a host
/// reading this environment finds its records before the mirror -- real records
/// win over a mirror, and a leftover tree still looks real -- and so reports the
/// toolchain the environment replaced rather than the one it now runs. That is
/// the pin every later make-time solve is gated on, and it is silent.
///
/// The records go first and their loss is fatal to the update: while they are
/// readable the environment describes itself wrongly, which is worse than
/// stopping. Reclaiming the rest is only disk, so it is reported and not fatal.
fn retire_host_prefix(pixi_dir: &std::path::Path) -> Result<()> {
    let prefix = morloc_deps::abi::conda_prefix(pixi_dir);
    let meta = prefix.join("conda-meta");
    if !is_populated(&meta) {
        return Ok(());
    }
    std::fs::remove_dir_all(&meta).map_err(|e| {
        ManagerError::EnvError(format!(
            "the conda prefix an older mim left at '{}' cannot be removed ({e}). While \
             it is there this environment reports the toolchain it replaced rather than \
             the one it now runs, so the update stops here: remove that directory and \
             run it again.",
            prefix.display()
        ))
    })?;
    match std::fs::remove_dir_all(&prefix) {
        Ok(()) => eprintln!(
            "Removed the conda prefix an older mim left on the host at '{}'.",
            prefix.display()
        ),
        Err(e) => eprintln!(
            "Warning: the conda prefix an older mim left at '{}' is inert but could not \
             be reclaimed ({e}). It can be deleted by hand.",
            prefix.display()
        ),
    }
    Ok(())
}

/// The shell run against a freshly installed prefix, before anything is built
/// against it.
///
/// It does two things the host cannot do for a container environment, because
/// the prefix is on an engine volume the host cannot read. First it refuses a
/// prefix whose filesystem folds letter case: conda ships files whose names
/// differ only in case (the Linux kernel headers alone ship eight such pairs
/// with different contents), and such a filesystem merges them into one file
/// holding the wrong bytes -- a toolchain that is not what the lockfile
/// describes, with nothing to show for it at build time. Then it mirrors the
/// `conda-meta` records onto the bind-mounted project dir, which is how the host
/// reads back what was installed (`morloc_deps::abi::meta_dir`).
///
/// Written as shell rather than a `mim` subcommand because a dev environment
/// materializes before any mim agent is staged into its image.
fn prefix_postinstall_script() -> String {
    let prefix = format!("{}/.pixi/envs/default", paths::CONTAINER_PIXI_DIR);
    let pixi_dir = paths::CONTAINER_PIXI_DIR;
    let mirror = morloc_deps::abi::CONDA_META_MIRROR;
    format!(
        r#"probe="{prefix}/.mim-case-probe-A"
touch "$probe"
if [ -e "{prefix}/.mim-case-probe-a" ]; then
  rm -f "$probe"
  echo "the conda prefix was installed on a filesystem that folds letter case, which" >&2
  echo "merges conda files whose names differ only in case into one file holding the" >&2
  echo "wrong contents. This is the container engine's storage, not the host's: check" >&2
  echo "that the engine's data root is on a case-sensitive filesystem." >&2
  exit 1
fi
rm -f "$probe"
rm -rf "{pixi_dir}/{mirror}.new"
cp -a "{prefix}/conda-meta" "{pixi_dir}/{mirror}.new"
rm -rf "{pixi_dir}/{mirror}"
mv "{pixi_dir}/{mirror}.new" "{pixi_dir}/{mirror}"
"#
    )
}

/// Where the container materialize writes the compiler's `morloc init --check`
/// report, relative to the environment's data dir (mounted as its state).
const BINDINGS_CHECK_FILE: &str = ".bindings-check.json";

/// Solve the pixi env + build the morloc runtime shims INSIDE a container,
/// writing into the host-mounted `/env` and MORLOC_HOME. Runs as the host UID
/// (keep-id via `container_run`), so the results are host-owned and writable by
/// a later in-container `morloc make`.
fn materialize_container_env(
    target: arch::ContainerTarget,
    image: &str,
    env_dir: &std::path::Path,
    build_runtime: bool,
    check_bindings: bool,
) -> Result<()> {
    let engine = target.engine;
    let v_data_dir = env_dir.to_string_lossy().to_string();
    // Solve /env from its mounted pixi.toml/lock. For a release env, also activate
    // the now-solved toolchain and build libmorloc/nexus into MORLOC_HOME. A dev
    // env skips that: the developer builds the runtime (via `morloc init`) from the
    // source tree, so provisioning stops at the pixi env.
    let mut script = format!("set -e\n{pixi} install --locked\n", pixi = paths::CONTAINER_PIXI_BIN);
    script.push_str(&prefix_postinstall_script());
    if build_runtime {
        script.push_str(&dockerfile::conda_activate_lines().join("\n"));
        script.push_str(
            "\nfor t in \"${CC:-}\" \"${CXX:-}\"; do case \"$(command -v \"${t%% *}\")\" in \"$CONDA_PREFIX\"/bin/*) ;; *) echo \"the conda toolchain activation names no compiler program in $CONDA_PREFIX/bin ('$t')\" >&2; exit 1 ;; esac; done",
        );
        // Strict conda: build shims against ONLY the activated conda prefix's tools
        // (never a stray host python/R) so they are ABI-coherent with the env's
        // interpreter and a build failure aborts loudly.
        script.push_str(&format!(
            "\nexport {}=1\nmorloc init -f\n",
            envagent::ENV_STRICT_CONDA
        ));
        if check_bindings {
            script.push_str(&format!(
                "morloc init --check > {state}/{BINDINGS_CHECK_FILE} || rm -f {state}/{BINDINGS_CHECK_FILE}\n",
                state = paths::CONTAINER_MORLOC_STATE
            ));
        }
    }
    let cfg = materialize_config(target, image, &v_data_dir, script, volume_suffix(detect_selinux()));
    let (status, _out, stderr) = crate::container::container_run(engine, &cfg)?;
    if !status.success() {
        let what = if build_runtime { "pixi install + morloc init" } else { "pixi install" };
        return Err(ManagerError::EnvError(format!(
            "environment materialization ({what}) failed:\n{}",
            stderr.trim()
        )));
    }
    // The volume holds this environment's prefix now, so anything at the host path
    // belongs to the layout it was provisioned into before. Conditional on the
    // mirror the postinstall step writes: with no mirror there would be nothing
    // left to read the environment through.
    let pixi_dir = env_dir.join("pixi");
    if is_populated(&pixi_dir.join(morloc_deps::abi::CONDA_META_MIRROR)) {
        retire_host_prefix(&pixi_dir)?;
    }
    Ok(())
}

/// The container that solves an environment's prefix and, for a release
/// environment, builds its runtime with `script`.
fn materialize_config(
    target: arch::ContainerTarget,
    image: &str,
    v_data_dir: &str,
    script: String,
    selinux_suffix: &str,
) -> crate::container::RunConfig {
    let (bind_mounts, volumes) = base_mounts(v_data_dir);
    crate::container::RunConfig {
        image: image.to_string(),
        bind_mounts,
        volumes,
        ports: Vec::new(),
        publish_host: None,
        network: None,
        env: paths::oci_base_env(paths::CONTAINER_MORLOC_HOME),
        secret_env: Vec::new(),
        read_only: false,
        interactive: false,
        remove_after: true,
        name: None,
        shm_size: None,
        command: Some(vec!["bash".to_string(), "-c".to_string(), script]),
        work_dir: Some(paths::CONTAINER_PIXI_DIR.to_string()),
        selinux_suffix: selinux_suffix.to_string(),
        label_disable: false,
        hardened: false,
        extra_flags: Vec::new(),
        platform: target.platform(),
    }
}

/// First 16 hex chars of the SHA-256 of `data` -- a stable short digest.
fn short_hash(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    provision::hex_lower(&Sha256::digest(data)[..8])
}

/// The image/toolchain cache key for a dev env: the rendered pixi manifest and the
/// rendered Dockerfile (which encodes the base image, pixi version, apt list, and
/// baked ghcup/stack/cargo toolchain). A change to either re-solves + rebuilds the
/// image and re-materializes the pixi env. Distinct from the release `cache_key`,
/// which fingerprints a prebuilt compiler binary that does not exist in a dev env.
fn dev_image_key(world_digest: &str, dockerfile: &str) -> String {
    format!("{world_digest}\n# dockerfile: {}", short_hash(dockerfile.as_bytes()))
}

/// Provision a dev environment: build the image (base + baked ghcup/stack/cargo
/// toolchain) and materialize the pixi env for `source`, returning the image tag.
/// The compiler + runtime are the developer's to build from the source tree.
/// Sibling of `build_requirement_derived_image`; diverges because there is no
/// prebuilt compiler to download/stage and the image bakes nothing from the source.
pub(crate) fn build_dev_container_image(
    lock: &envstore::EnvLock,
    scope: Scope,
    name: &str,
    target: arch::ContainerTarget,
    program_specs: &[envspec::EnvSpec],
    source: &std::path::Path,
    lang_pins: &[(String, Option<String>)],
    system_packages: &[String],
    conda_packages: &[String],
    stdlib_version: &str,
    base_image: &str,
    one_shot_flags: &[String],
) -> Result<String> {
    let arch::ContainerTarget { engine, arch } = target;
    morloc_deps::layout::validate_source(source).map_err(ManagerError::EnvError)?;

    // Parse the source tree's YAMLs (no compiler exists yet) for the pixi solve
    // (pool runtimes + C/Rust toolchain) and the dev-only apt list.
    let support = langsupport::LangSupport::from_source_dir(source, stdlib_version)?;
    // The dev image apt-installs the compiler's build deps (dev-apt from the source)
    // alongside any user --system-packages. Both drive the Dockerfile AND the image
    // cache key, so an edit to either re-solves + rebuilds the image.
    let mut apt_packages = support.dev_apt.clone();
    apt_packages.extend(system_packages.iter().cloned());

    // Script-provisioned languages (futhark) install via a container script at image
    // build. A dev env is docker/podman-only, so this gate is defensive.
    let script_langs = script_provisioned_langs(lang_pins, &support);
    reject_script_langs_off_oci(&script_langs, Some(engine))?;
    let install_names: Vec<String> = script_langs.iter().map(|(l, _)| l.clone()).collect();

    // The host renders + locks the pixi manifest before the container exists, so
    // it pins the container's Linux platform at the env's architecture (never the
    // host platform, which would lock `osx-*` on a macOS host and fail the
    // in-container `pixi install --locked`).
    let platform = arch.conda_platform();
    let (specs, lang_spec, requirements) =
        build_env_requirements(stdlib_version, &platform, program_specs, lang_pins, conda_packages, &support)?;
    let manifest = pixi::render_manifest(&requirements);
    let image_tag = environment::env_image_tag(scope, name);

    let env_dir = cfg::env_data_dir(scope, name);
    let context = env_dir.join(CONTAINER_BUILD_SUBDIR);
    // Host-mounted dirs: the pixi env (/env), MORLOC_HOME, and the compiler install
    // target (dev-bin, mounted at CONTAINER_RUNTIME_BIN at run time so the compiler
    // the developer builds from source lands on PATH). Heavy build artifacts
    // (.stack-work, cargo target) land in the developer's own mounted checkout.
    let pixi_host = env_dir.join("pixi");
    for d in [&pixi_host, &env_dir.join("runtime"), &env_dir.join(DEV_BIN_SUBDIR)] {
        std::fs::create_dir_all(d)
            .map_err(|e| ManagerError::EnvError(format!("cannot create {}: {e}", d.display())))?;
    }

    // Render the dev Dockerfile up front so its exact content gates the image cache:
    // any Dockerfile change (base image, pixi version, apt list, baked ghcup) then
    // invalidates the key automatically, with no hand-maintained version marker.
    let cert_file = cert::context_cert_rel(scope, name);
    let df_text = dockerfile::generate_dockerfile(&dockerfile::DockerfileInput {
        base_image,
        pixi_version: provision::PIXI_VERSION,
        morloc_home: paths::CONTAINER_MORLOC_HOME,
        extras: &dockerfile::BuildExtras { system_packages: apt_packages.clone() },
        lang_installs: &install_names,
        dev: true,
        cert_file: cert_file.as_deref(),
    });
    // Persist even when the image is cache-fresh below (the rebuild block that
    // writes the context copy is skipped then), so `mim info` always reflects the
    // current render.
    persist_env_dockerfile(scope, name, &df_text);

    // Single cache key: the pixi manifest + the rendered Dockerfile + the CA
    // bundle contents. A change re-solves, rebuilds the image, and re-materializes
    // the pixi env; nothing else does (the developer owns the compiler build). The
    // install-script contents ride the key (the Dockerfile only names them), so
    // editing an install.sh rebuilds the image. The cert fragment rides too (the
    // Dockerfile only names the cert path), so a rotated CA rebuilds the image.
    let persisted_build_flags =
        cfg::read_flag_config(scope, name)?.materialize(Phase::Build, engine);
    let image_inputs = format!(
        "{df_text}{}{}{}{}",
        lang_installs_key_fragment(&script_langs),
        shellinit::editor_key_fragment(),
        cert::cache_fragment_for_env(scope, name),
        build_flags_key_fragment(&persisted_build_flags),
    );
    let img_key = dev_image_key(&pixi::requirement_digest(&requirements), &image_inputs);
    let marker = materialized_marker(scope, name, false);
    let up_to_date = std::fs::read_to_string(&marker).ok().as_deref() == Some(img_key.as_str());

    // Prime the requirements store unconditionally (like the native path), even
    // when the image is cache-fresh: the store reflects the env's config/inputs,
    // so a re-run with an unchanged manifest (e.g. re-adding a conda extra that was
    // already pinned) still refreshes it. Idempotent writes; the single writer for
    // both the toolchain pins and the conda extras.
    prime_requirements_store(lock, &env_dir, lang_spec.as_ref(), &dev_store_extras(conda_packages, &support))?;

    if !(up_to_date && container::image_exists_locally(engine, &image_tag)) {
        pixi::write_manifest(&pixi_host, &manifest)?;
        let pixi_bin = provision::provision_pixi(&provision::Trust::for_env(scope, name), scope)?;
        let ssl_cert = cert::host_bundle_if_present(scope, name);
        eprintln!("Solving + locking the dev environment with pixi...");
        pixi::lock(&pixi_host, &pixi_bin, ssl_cert.as_deref())?;
        if let Some((_, _, requirements)) = adopt_pulled_runtimes(
            &pixi_host, &platform, stdlib_version, &support, &specs, program_specs, lang_pins,
            conda_packages,
        )? {
            pixi::write_manifest(&pixi_host, &pixi::render_manifest(&requirements))?;
            pixi::lock(&pixi_host, &pixi_bin, ssl_cert.as_deref())?;
        }

        std::fs::create_dir_all(&context).map_err(|e| {
            ManagerError::EnvError(format!("cannot create {}: {e}", context.display()))
        })?;
        let df_path = context.join("Dockerfile");
        std::fs::write(&df_path, &df_text).map_err(|e| {
            ManagerError::EnvError(format!("cannot write {}: {e}", df_path.display()))
        })?;
        stage_lang_installs(&context, &script_langs)?;
        stage_editor_files(&context)?;
        // Copy the corp CA into the context so the Dockerfile's COPY resolves.
        cert::stage_into_context(scope, name, &context)?;

        eprintln!("Building the dev environment base image ({image_tag}) with {}...", engine.name());
        let cfg = crate::container::BuildConfig {
            dockerfile: df_path.to_string_lossy().to_string(),
            context: context.to_string_lossy().to_string(),
            tag: image_tag.clone(),
            build_args: Vec::new(),
            extra_flags: with_one_shot(persisted_build_flags, one_shot_flags),
            platform: target.platform(),
        };
        let status = crate::container::container_build_visible(engine, &cfg);
        if !status.success() {
            return Err(ManagerError::EngineError {
                engine,
                code: crate::container::exit_code_to_int(status),
                stderr: image_build_failure(arch, "dev environment base image build failed"),
            });
        }
    }

    // Materialize the pixi env (pool runtimes + toolchain) into the mounted /env when
    // the image key changed or it was never materialized. `pixi install --locked` is
    // idempotent; the marker is written only on success so a failure is never skipped.
    if !up_to_date {
        eprintln!("Provisioning the dev environment (pixi install)...");
        materialize_container_env(target, &image_tag, &env_dir, false, false)?;
        record_abi_lock_or_warn(&env_dir, name, stdlib_version, &support);
        let _ = std::fs::write(&marker, &img_key);
    }

    Ok(image_tag)
}

/// A foreign-architecture image builds and runs under the engine's emulation;
/// say so once, up front, since `morloc init` compiles the runtime in it.
pub(crate) fn warn_if_emulated(arch: arch::Arch) {
    if let Ok(host) = arch::Arch::host() {
        if arch != host {
            eprintln!(
                "Note: building an image for {arch} on an {host} host; the build runs \
                 under the engine's emulation (Rosetta or QEMU) and is much slower than \
                 native."
            );
        }
    }
}

/// The failure text for an image build, naming the emulation prerequisite when
/// the image is foreign to the host: that is the one cause the engine reports
/// only as an opaque `exec format error` from inside a RUN step.
fn image_build_failure(arch: arch::Arch, what: &str) -> String {
    if arch.is_foreign_to_host() {
        format!(
            "{what}. The image targets {arch}, which this host runs through emulation: \
             if the output above shows `exec format error`, the engine has no emulator \
             for {arch} registered (Docker Desktop provides one; on Linux install \
             qemu-user-static and its binfmt registration)."
        )
    } else {
        what.to_string()
    }
}

/// Stage each script-provisioned language's install.sh into the image build
/// context as `install-<lang>.sh` (COPY-ed + run by the generated Dockerfile), and
/// return the language names for `DockerfileInput.lang_installs`.
fn stage_lang_installs(
    context: &std::path::Path,
    langs: &[(String, String)],
) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for (lang, script) in langs {
        std::fs::create_dir_all(context).map_err(|e| {
            ManagerError::EnvError(format!("cannot create {}: {e}", context.display()))
        })?;
        let p = context.join(format!("install-{lang}.sh"));
        std::fs::write(&p, script)
            .map_err(|e| ManagerError::EnvError(format!("cannot write {}: {e}", p.display())))?;
        names.push(lang.clone());
    }
    Ok(names)
}

/// Stage the editor syntax files the generated Dockerfile COPYs.
pub(crate) fn stage_editor_files(context: &std::path::Path) -> Result<()> {
    shellinit::stage_editor_files(context).map_err(|e| {
        ManagerError::EnvError(format!(
            "cannot stage editor files into {}: {e}",
            context.display()
        ))
    })
}

/// A cache-key fragment for the staged install scripts: their names AND contents,
/// so adding/removing a script-language OR editing its install.sh rebuilds the
/// image (the generated Dockerfile only names the scripts, it does not embed them).
fn lang_installs_key_fragment(langs: &[(String, String)]) -> String {
    if langs.is_empty() {
        return String::new();
    }
    let blob: String = langs.iter().map(|(l, s)| format!("# install {l}\n{s}\n")).collect();
    format!("# lang-installs: {}\n{blob}", short_hash(blob.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::argv_text;

    /// The container that solves and builds an environment, per engine.
    #[test]
    fn materialize_launches_are_unchanged() {
        let data = tempfile::tempdir().unwrap();
        let d = data.path().to_string_lossy().to_string();
        let mut out = String::new();
        for engine in [ContainerEngine::Podman, ContainerEngine::Docker, ContainerEngine::Apptainer] {
            let target = arch::ContainerTarget { engine, arch: arch::Arch::X86_64 };
            let cfg = materialize_config(target, "img:1", &d, "set -e\necho build".to_string(), ":z");
            out.push_str(&format!("== {}\n{}\n\n", engine.name(), argv_text(engine, &cfg, data.path())));
        }
        crate::testsupport::golden("launch/materialize.txt", &out);
    }

    #[test]
    fn the_postinstall_step_refuses_a_case_folding_prefix_and_mirrors_the_records() {
        let script = prefix_postinstall_script();
        let prefix = format!("{}/.pixi/envs/default", paths::CONTAINER_PIXI_DIR);
        // Probes the prefix itself, under both spellings, and exits on a fold.
        assert!(script.contains(&format!("{prefix}/.mim-case-probe-A")), "{script}");
        assert!(script.contains(&format!("{prefix}/.mim-case-probe-a")), "{script}");
        assert!(script.contains("exit 1"), "{script}");
        // Leaves the records where a host reading this environment looks.
        assert!(
            script.contains(&format!(
                "{}/{}",
                paths::CONTAINER_PIXI_DIR,
                morloc_deps::abi::CONDA_META_MIRROR
            )),
            "{script}"
        );
    }

    #[test]
    fn retiring_the_host_prefix_leaves_the_mirror_as_the_answer() {
        let dir = tempfile::tempdir().unwrap();
        let pixi = dir.path().join("pixi");
        // A materialized environment whose previous layout is still lying around:
        // records in the volume's mirror, and an older prefix at the host path.
        let prefix = morloc_deps::abi::conda_prefix(&pixi);
        std::fs::create_dir_all(prefix.join("conda-meta")).unwrap();
        std::fs::write(prefix.join("conda-meta").join("python-3.13.1-h1.json"), "{}").unwrap();
        std::fs::create_dir_all(prefix.join("bin")).unwrap();
        let mirror = pixi.join(morloc_deps::abi::CONDA_META_MIRROR);
        std::fs::create_dir_all(&mirror).unwrap();
        std::fs::write(mirror.join("python-3.14.0-h2.json"), "{}").unwrap();

        // Records that are really there win, so until the leftover goes it is what
        // this environment gets described by.
        assert_eq!(morloc_deps::abi::meta_dir(&pixi), prefix.join("conda-meta"));
        retire_host_prefix(&pixi).unwrap();
        assert_eq!(morloc_deps::abi::meta_dir(&pixi), mirror);
        assert!(!prefix.exists(), "the whole tree goes, not just its records");
    }

    #[test]
    fn retiring_is_silent_when_no_prefix_was_left_behind() {
        let dir = tempfile::tempdir().unwrap();
        let pixi = dir.path().join("pixi");
        std::fs::create_dir_all(&pixi).unwrap();
        // Every materialize after the first one lands here.
        retire_host_prefix(&pixi).unwrap();
    }

    #[test]
    fn build_flags_ride_the_image_cache_key() {
        // A changed `build:` section must rebuild the image on the next update;
        // an empty one must not perturb the key of an environment that never
        // had flags.
        assert_eq!(build_flags_key_fragment(&[]), "");
        let frag = build_flags_key_fragment(&["--pull".to_string(), "--no-cache".to_string()]);
        assert!(frag.contains("--pull --no-cache"), "{frag}");
        assert!(frag.ends_with('\n'), "{frag:?}");
    }

    #[test]
    fn cache_key_folds_system_packages() {
        let bin = std::path::Path::new("/nonexistent/morloc");
        let base = cache_key("manifest", bin, &[]);
        // No packages: no extra line, so envs declaring none keep a stable key.
        assert!(!base.contains("system-packages"));
        // Declaring one changes the key so the image is rebuilt.
        let with_pkg = cache_key("manifest", bin, &["jq".to_string()]);
        assert_ne!(base, with_pkg);
        assert!(with_pkg.contains("# system-packages: jq"));
    }

    #[test]
    fn dev_image_key_hashes_dockerfile_and_manifest() {
        let a = dev_image_key("manifest", "FROM debian\nRUN apt-get install foo");
        // A different Dockerfile (e.g. an added apt package or a ghcup change)
        // changes the key.
        let b = dev_image_key("manifest", "FROM debian\nRUN apt-get install foo bar");
        assert_ne!(a, b);
        // Same inputs -> same key.
        assert_eq!(a, dev_image_key("manifest", "FROM debian\nRUN apt-get install foo"));
        // The manifest still participates.
        assert_ne!(a, dev_image_key("other", "FROM debian\nRUN apt-get install foo"));
    }
}
