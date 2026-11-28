//! Generate a Dockerfile that builds a morloc environment image from the SAME
//! requirement->pixi lowering the native backend uses.
//!
//! The image is requirement-derived, not hand-authored: a base image, a pinned
//! pixi, the environment's `pixi.toml`/`pixi.lock`, the pinned morloc compiler +
//! Rust source, and `morloc init` run against the pixi toolchain (which builds
//! libmorloc.so + morloc-nexus from that source). Container and native thus
//! share one source of truth (the pixi manifest); they differ only in
//! isolation. Build-extras (OS packages conda cannot provide) are the one
//! container-only input -- native has no build layer.
use crate::paths::CONTAINER_PIXI_BIN;
use crate::paths::CONTAINER_PIXI_DIR;

/// Build-time extras that conda cannot provide. `system_packages` are installed
/// with the base image's package manager (assumed Debian-family `apt`). Extra
/// conda channels are NOT here -- they belong in the `pixi.toml` the manifest
/// renderer produces.
#[derive(Debug, Clone, Default)]
pub struct BuildExtras {
    pub system_packages: Vec<String>,
}

/// Inputs to the Dockerfile generator. The `pixi.toml`, `pixi.lock`, and the
/// `runtime/` directory (morloc compiler + Rust source) are supplied through the
/// build context (COPY-ed in), not here; this struct carries only the
/// image-shape parameters.
pub struct DockerfileInput<'a> {
    /// Base image (glibc + a Debian-family package manager), fully
    /// qualified so podman needs no short-name registry config,
    /// e.g. "docker.io/library/ubuntu:24.04".
    pub base_image: &'a str,
    /// Pinned pixi version without a leading 'v', e.g. "0.76.2".
    pub pixi_version: &'a str,
    /// In-image MORLOC_HOME (where `morloc init` installs the shims).
    pub morloc_home: &'a str,
    /// Build-extras (container-only OS packages).
    pub extras: &'a BuildExtras,
    /// Script-provisioned languages (e.g. futhark) whose `install.sh` the builder
    /// has written into the build context as `install-<lang>.sh`. Each is COPY-ed
    /// in and run at image build. OCI-only (only the Dockerfile path supports it).
    pub lang_installs: &'a [String],
    /// Dev environment: the compiler + Rust source are NOT baked in (they are
    /// built from a source tree at materialize time), so the
    /// `COPY runtime/` step and the baked `MORLOC_RUNTIME_DIR` are omitted;
    /// `CONTAINER_RUNTIME_BIN` becomes a mount target instead.
    pub dev: bool,
    /// Build-context-relative path to a corporate CA PEM (e.g. "certs/corp.pem"),
    /// or `None`. When set it is trusted before any network `RUN`. See [`crate::cert`].
    pub cert_file: Option<&'a str>,
}

/// In-image path of the activation wrapper this generator writes. Every
/// container process goes through it: it exports CONDA_PREFIX and runs pixi's
/// shell-hook, which sets PATH and sources the conda `activate.d` scripts that
/// supply $CC/$AR and each language's runtime environment (an image without pixi
/// sources them directly).
pub const ACTIVATE_WRAPPER: &str = "/usr/local/bin/morloc-activate";

/// Inputs to the deployment-image generator. See [`generate_deploy_dockerfile`].
pub struct DeployDockerfileInput<'a> {
    /// The environment's own image. It carries pixi (to install the toolchain),
    /// the activation wrapper, and the morloc compiler that a sandboxed eval
    /// forks, so a deployment image is that image with the environment's
    /// mounted halves baked in rather than a fresh base.
    pub base_image: &'a str,
    /// The image's default command: the router invocation that serves the
    /// environment's exposed set, built by the same function the manager uses to
    /// launch a serve. Empty when the environment exposed nothing, which leaves
    /// the image a command line with no default command.
    pub cmd: &'a [String],
    /// Optional state directories present in the frozen artifact
    /// (`fdb`, `src`, `modules`), in the order they should be copied.
    pub optional_state: &'a [String],
    /// Port the router listens on inside the image.
    pub http_port: u16,
    /// Image labels, as `(key, value)`, describing what was frozen. An image
    /// that has left the manager's world has nothing tracking it, so what it
    /// holds has to travel inside it.
    pub labels: &'a [(String, String)],
    /// Emit a HEALTHCHECK: only for an image that serves, since one probing
    /// an endpoint nothing listens on reports a working CLI image unhealthy.
    pub healthcheck: bool,
}

/// Inputs to the slim deployment-image generator. See
/// [`generate_slim_dockerfile`].
pub struct SlimDockerfileInput<'a> {
    /// The environment's own image, used only as the first stage: it has pixi
    /// and the lock reproduces the toolchain in it, which is then cut down.
    pub env_image: &'a str,
    /// The base the environment's image was built on. The final stage starts
    /// from it, so the system packages the environment apt-installed have the
    /// same names and the C library is the one the programs were validated
    /// against.
    pub base_image: &'a str,
    /// The environment's container-only system packages, installed again in
    /// the final stage.
    pub extras: &'a BuildExtras,
    /// Build-context-relative corporate CA PEM, as for the environment image.
    pub cert_file: Option<&'a str>,
    pub cmd: &'a [String],
    pub optional_state: &'a [String],
    pub http_port: u16,
    pub labels: &'a [(String, String)],
    pub healthcheck: bool,
}

/// Render the Dockerfile that turns a frozen environment into a self-contained
/// deployment image. Deterministic for a given input.
///
/// An environment is an image plus three host-side pieces, and this bakes the
/// two the image lacks. The runtime (MORLOC_HOME) is copied because it was
/// built after the image was: the nexus, libmorloc, the language bindings and
/// every installed program's launcher live there. The toolchain is *installed*
/// rather than copied, from the lock the artifact carries -- the solved prefix
/// is engine storage rather than a directory, and reinstalling from the lock is
/// what makes the artifact reproducible instead of merely copied.
///
/// Every path here is the one the environment itself uses, and that is a
/// requirement rather than a tidiness. A compiled pool carries absolute paths
/// baked in at compile time: a Python pool's first statement puts
/// `<MORLOC_HOME>/opt`, `<MORLOC_STATE>/src/morloc/plane` and
/// `<MORLOC_STATE>/modules/python` on its search path as literals. An image
/// that collapsed the runtime and the state into one prefix, or moved either,
/// would leave every pool unable to find the binding it calls through. The
/// conda prefix is installed at the environment's path for the same reason: the
/// bindings were linked against it, and a Python binding carries the
/// interpreter's ABI tag in its own filename.
///
/// The image is a CLI and a server at once, which is the point of deriving both
/// from one type. The entrypoint is the activation wrapper alone, so the default
/// command serves the router while `docker run <image> <program> <args>` runs
/// the same programs through their generated command line.
///
/// The default command comes from the environment's exposed set, so the image
/// serves what its author declared rather than everything that happened to be
/// installed alongside it.
pub fn generate_deploy_dockerfile(input: &DeployDockerfileInput) -> String {
    let mh = crate::paths::CONTAINER_MORLOC_HOME;
    let state = crate::paths::CONTAINER_MORLOC_STATE;
    let env_dir = crate::paths::CONTAINER_PIXI_DIR;
    let mut out = String::new();
    out.push_str("# Auto-generated by mim; do not edit\n");
    out.push_str(&format!("FROM {}\n\n", input.base_image));

    // Ordered by how often each step's inputs change, cheapest to invalidate
    // last. Solving the toolchain is minutes and its inputs move rarely, so it
    // goes first; the programs are seconds and move every build, so they go
    // last. Reversing any of this makes an ordinary rebuild reinstall conda.
    out.push_str("# The toolchain, reinstalled from the lock the artifact carries\n");
    out.push_str(&format!("COPY pixi/ {env_dir}/\n"));
    out.push_str(&format!(
        "RUN {} install --locked --manifest-path {env_dir}/pixi.toml\n\n",
        crate::paths::CONTAINER_PIXI_BIN
    ));

    // MORLOC_HOME/bin holds the nexus and every installed program's launcher.
    // The base image does not have it on PATH -- in a pliable environment it is
    // a mount that only exists at run time -- so a deployment image that skipped
    // this would have no `morloc-nexus` to run.
    out.push_str("# The runtime's binaries: the nexus, and a launcher per program\n");
    out.push_str(&format!("ENV PATH=\"{mh}/bin:${{PATH}}\"\n"));
    out.push_str(&format!("ENV {}={mh}\n", crate::envvars::HOME));
    out.push_str(&format!("ENV {}={state}\n\n", crate::envvars::STATE));

    // The base image points $HOME at a directory under the state root, which in
    // a pliable environment the state mount supplies. Nothing mounts it here, and
    // the frozen environment's own home is dotfiles and caches rather than
    // anything a deployment needs, so an empty writable one is created instead.
    // Pool processes touch $HOME (a matplotlib config, an R temp dir) and a
    // sandboxed eval builds under it, so a dangling one fails them at the point
    // of first use. World-writable because the image does not know what user it
    // will be run as.
    out.push_str(&writable_state_block());

    out.push_str("# The runtime, built into the environment after its image was\n");
    out.push_str(&format!("COPY runtime/ {mh}/\n\n"));

    out.push_str("# Installed programs and the module sources behind them\n");
    out.push_str(&format!("COPY exe/ {state}/exe/\n"));
    for dir in input.optional_state {
        out.push_str(&format!("COPY {dir}/ {state}/{dir}/\n"));
    }
    out.push('\n');

    if input.healthcheck {
        out.push_str("# Liveness for container orchestrators\n");
        out.push_str(&format!(
            "HEALTHCHECK --interval=30s --timeout=5s --retries=3 \\\n  \
             CMD curl -sf http://localhost:{}/health || exit 1\n\n",
            input.http_port
        ));
    }

    if !input.labels.is_empty() {
        out.push_str("# What this image holds, for whoever meets it without its environment\n");
        for (key, value) in input.labels {
            out.push_str(&format!("LABEL {key}=\"{}\"\n", escape_label(value)));
        }
        out.push('\n');
    }

    if input.cmd.is_empty() {
        out.push_str("# The environment presents no views, so this image is a command line:\n");
        out.push_str("#   docker run <image> <program> <args>   (or podman run)\n");
        out.push_str(&format!("ENTRYPOINT [\"{ACTIVATE_WRAPPER}\"]\n"));
        return out;
    }
    out.push_str("# Serve by default; any other command runs against the same programs\n");
    out.push_str(&format!("ENTRYPOINT [\"{ACTIVATE_WRAPPER}\"]\n"));
    out.push_str(&exec_form("CMD", input.cmd));
    out
}

/// The two directories under the state root a running program writes to. The
/// nexus caches under $HOME and the router logs each daemon's startup under
/// `<state>/logs`; nothing mounts either in a deployment image, so both are
/// created world-writable, because the image cannot know what user runs it.
/// HOME is baked as well: the base image only symlinks it into the state root,
/// and an engine gives a user with no passwd entry `HOME=/`.
fn writable_state_block() -> String {
    let state = crate::paths::CONTAINER_MORLOC_STATE;
    let home = crate::paths::CONTAINER_HOME;
    format!(
        "# A writable HOME and log directory, both under the state root\n\
         RUN mkdir -p {state}/home {state}/logs && chmod 1777 {state}/home {state}/logs\n\
         ENV HOME={home}\n\n"
    )
}

/// Build-context file listing the prefix-relative paths the slim image
/// deletes, NUL-separated, and its companion naming the removed records.
pub const PRUNE_FILES: &str = "prune.txt";
pub const PRUNE_RECORDS: &str = "prune-records.txt";

/// Render the Dockerfile for a slim deployment image: the programs and what
/// runs them, without what built them.
///
/// Two stages. The first is the environment's image with the toolchain
/// reinstalled from the lock, exactly as the full deployment image begins, and
/// then cut: the manager has computed, from the environment's own package
/// records, the files of every package that exists to build things and of
/// whatever only those packages pulled in. The stage checks that each record
/// it is about to delete is present -- the list was computed against the same
/// lock, so a missing record means the list does not describe this prefix --
/// and deletes the files. The second stage starts from the base the
/// environment was built on and copies in the survivors, the runtime, and the
/// programs. Bytes deleted in the first stage never reach the second, which
/// is why the cut is a stage rather than a `RUN rm` in the full image.
///
/// The final stage has no pixi, so the activation wrapper does not call it:
/// PATH is baked, and the wrapper exports the prefix and sources whatever
/// `activate.d` scripts survived. The compiler activation scripts belong to
/// packages the cut removed. Everything else -- the paths, the entrypoint, the
/// default command -- is as in the full image, for the same reasons.
pub fn generate_slim_dockerfile(input: &SlimDockerfileInput) -> String {
    let mh = crate::paths::CONTAINER_MORLOC_HOME;
    let state = crate::paths::CONTAINER_MORLOC_STATE;
    let env_dir = crate::paths::CONTAINER_PIXI_DIR;
    let prefix = format!("{env_dir}/.pixi/envs/default");
    let mut out = String::new();
    out.push_str("# Auto-generated by mim; do not edit\n");
    out.push_str("# Stage 1: the toolchain, reproduced from the lock, then cut down to what runs\n");
    out.push_str(&format!("FROM {} AS toolchain\n", input.env_image));
    out.push_str(&format!("COPY pixi/ {env_dir}/\n"));
    out.push_str(&format!(
        "RUN {} install --locked --manifest-path {env_dir}/pixi.toml\n",
        crate::paths::CONTAINER_PIXI_BIN
    ));
    out.push_str(&format!("COPY {PRUNE_RECORDS} {PRUNE_FILES} /tmp/\n"));
    out.push_str(&format!(
        "RUN cd {prefix} \\\n \
         && while IFS= read -r rec; do test -f \"conda-meta/$rec\" \\\n      \
         || {{ echo \"conda-meta/$rec is not installed; the prune list does not describe this prefix\" >&2; exit 1; }}; \\\n    \
         done < /tmp/{PRUNE_RECORDS} \\\n \
         && xargs -0 -r rm -f < /tmp/{PRUNE_FILES}\n\n"
    ));

    out.push_str("# Stage 2: the base the environment was built on, carrying only what runs\n");
    out.push_str(&format!("FROM {}\n", input.base_image));
    out.push_str("ENV DEBIAN_FRONTEND=noninteractive\n\n");
    if let Some(cert_file) = input.cert_file {
        out.push_str("# Corporate CA bundle (trusted by the programs' own network calls)\n");
        out.push_str(&format!(
            "COPY {cert_file} /usr/local/share/ca-certificates/morloc-corp.crt\n\n"
        ));
    }
    out.push_str(&apt_block(input.extras, input.cert_file.is_some(), false, false));
    if input.cert_file.is_some() {
        out.push_str("# Trust the corporate CA across the toolchain\n");
        out.push_str("ENV");
        for var in crate::cert::CERT_ENV_VARS {
            out.push_str(&format!(" {var}={}", crate::cert::CONTAINER_CA_BUNDLE));
        }
        out.push_str("\n\n");
    }
    out.push_str("# Env-owned home (symlink into the state root)\n");
    out.push_str(&format!(
        "RUN mkdir -p /home && ln -sfn {state}/home {}\n\n",
        crate::paths::CONTAINER_HOME
    ));
    if input.base_image.contains("ubuntu") {
        out.push_str("# Reclaim UID/GID 1000 from the preinstalled base user\n");
        out.push_str(
            "RUN userdel -r ubuntu 2>/dev/null || true; groupdel ubuntu 2>/dev/null || true\n\n",
        );
    }

    out.push_str("# The cut-down toolchain, at the path the programs were linked against\n");
    out.push_str(&format!("COPY --from=toolchain {env_dir}/ {env_dir}/\n\n"));
    out.push_str("# The runtime, without its headers and the source it was built from\n");
    out.push_str(&format!("COPY runtime/ {mh}/\n\n"));
    out.push_str("# Installed programs and the module sources behind them\n");
    out.push_str(&format!("COPY exe/ {state}/exe/\n"));
    for dir in input.optional_state {
        out.push_str(&format!("COPY {dir}/ {state}/{dir}/\n"));
    }
    out.push('\n');
    out.push_str(&writable_state_block());

    out.push_str("# No pixi in this image: PATH is baked rather than produced by a shell hook\n");
    out.push_str(&format!(
        "ENV PATH=\"{mh}/bin:{}:{}\"\n",
        crate::paths::CONTAINER_PIXI_ENV_BIN,
        crate::paths::CONTAINER_PATH_TAIL
    ));
    out.push_str(&format!("ENV {}={mh}\n", crate::envvars::HOME));
    out.push_str(&format!("ENV {}={state}\n", crate::envvars::STATE));
    out.push_str(&format!("ENV CONDA_PREFIX={prefix}\n"));
    out.push_str("ENV LANG=C.UTF-8 LC_ALL=C.UTF-8\n\n");

    if input.healthcheck {
        out.push_str("# Liveness for container orchestrators\n");
        out.push_str(&format!(
            "HEALTHCHECK --interval=30s --timeout=5s --retries=3 \\\n  \
             CMD curl -sf http://localhost:{}/health || exit 1\n\n",
            input.http_port
        ));
    }
    if !input.labels.is_empty() {
        out.push_str("# What this image holds, for whoever meets it without its environment\n");
        for (key, value) in input.labels {
            out.push_str(&format!("LABEL {key}=\"{}\"\n", escape_label(value)));
        }
        out.push('\n');
    }

    out.push_str("# Env identity + activation of what survived, for every container process\n");
    out.push_str(&activation_script(
        &identity_block(false),
        &slim_activate_lines(),
    ));
    out.push_str(&format!("ENTRYPOINT [\"{ACTIVATE_WRAPPER}\"]\n"));
    if input.cmd.is_empty() {
        return out;
    }
    out.push_str(&exec_form("CMD", input.cmd));
    out
}

/// An exec-form instruction: each argument a JSON string, so no argument can
/// split, join or end the instruction.
fn exec_form(instruction: &str, args: &[String]) -> String {
    let quoted: Vec<String> = args
        .iter()
        .map(|a| serde_json::to_string(a).expect("a string serializes"))
        .collect();
    format!("{instruction} [{}]\n", quoted.join(", "))
}

/// Make a label value safe inside the double-quoted form. Label values are
/// free text -- a module synopsis, a list of program names -- and an unescaped
/// quote or newline in one would end the instruction early and produce a
/// Dockerfile that fails to parse, or worse, parses as something else.
fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', " ")
}

/// The apt step every requirement-derived image starts with: the tools the
/// build needs before a conda environment exists, the identity shim, and the
/// container-only system packages. Shared by the environment image and the
/// slim deployment image, which starts from the same base and needs the same
/// system packages under the programs it carries. `editors` adds the editors an
/// interactive environment shell offers; the slim image has no shell user.
fn apt_block(extras: &BuildExtras, cert: bool, dev: bool, editors: bool) -> String {
    let mut out = String::new();
    out.push_str("# Base tools + build-extras (system packages conda cannot provide)\n");
    out.push_str("RUN apt-get update \\\n");
    out.push_str(
        " && apt-get install -y --no-install-recommends ca-certificates curl libnss-wrapper",
    );
    if editors {
        for pkg in crate::shellinit::EDITOR_PACKAGES {
            out.push_str(&format!(" {pkg}"));
        }
    }
    for pkg in &extras.system_packages {
        out.push_str(&format!(" {pkg}"));
    }
    if dev {
        // A dev env builds the Haskell compiler from source with stack/GHC, which
        // needs a NATIVE GNU toolchain (gcc/ld/libc-dev) plus GHC's build deps
        // (libgmp, libtinfo/ncurses, libffi, libz, xz to unpack the bindist). This
        // must come from apt, NOT the conda env: conda ships a sysroot-wrapped
        // toolchain (x86_64-conda-linux-gnu-cc/-ld) whose CentOS-style /lib64
        // sysroot does not exist on the Ubuntu root, so GHC's Template Haskell
        // object load fails resolving /lib64/libc.so.6. The conda toolchain is
        // still the right one for building language pools (`morloc make`); only the
        // Haskell build is carved onto the native toolchain (see the stack shim
        // below). The morloc compiler is a standalone glibc binary, so building it
        // against the base OS toolchain is correct and needs no conda coherence.
        out.push_str(
            " build-essential libgmp-dev libncurses-dev libffi-dev zlib1g-dev xz-utils pkg-config",
        );
        // Passwordless sudo for the (non-root, host-UID) dev shell: `sudo` for the
        // capability, `libnss-extrausers` so setuid sudo can resolve the host UID
        // (nss_wrapper is LD_PRELOAD and thus invisible to setuid binaries).
        out.push_str(" sudo libnss-extrausers");
    }
    out.push_str(" \\\n");
    if cert {
        // Fold the corporate CA into the system trust store now that
        // ca-certificates is installed.
        out.push_str(" && update-ca-certificates \\\n");
    }
    out.push_str(&format!(
        " && ln -sf \"$(dpkg -L libnss-wrapper | grep -m1 '/libnss_wrapper\\.so$')\" {} \\\n",
        crate::paths::CONTAINER_NSS_WRAPPER_LIB
    ));
    out.push_str(" && rm -rf /var/lib/apt/lists/*\n");
    out.push('\n');

    out
}

/// The lines of the activation wrapper that establish who the process is.
/// See [`generate_dockerfile`] for why the two flavours differ.
fn identity_block(dev: bool) -> Vec<String> {
    if dev {
        let ex = crate::paths::CONTAINER_EXTRAUSERS_DIR;
        let home = crate::paths::CONTAINER_HOME;
        vec![
            // Fill any missing passwd/group entry (podman's keep-id injection may
            // already provide one; docker --user leaves the UID nameless). The two
            // are independent, so a host that has a passwd entry but no matching
            // group still gets its group synthesized.
            format!(
                "getent passwd \"$(id -u)\" >/dev/null 2>&1 || printf \"morloc:x:%s:%s:morloc:{home}:/bin/bash\\n\" \"$(id -u)\" \"$(id -g)\" >> {ex}/passwd 2>/dev/null || true"
            ),
            format!(
                "getent group \"$(id -g)\" >/dev/null 2>&1 || printf \"morloc:x:%s:\\n\" \"$(id -g)\" >> {ex}/group 2>/dev/null || true"
            ),
            // Match $USER to the resolved identity (podman's injected host username,
            // or extrausers' `morloc`); skip when the UID does not resolve, so USER
            // is never exported as an empty string.
            "_u=\"$(id -un 2>/dev/null)\"; [ -n \"$_u\" ] && export USER=\"$_u\" LOGNAME=\"$_u\"".to_string(),
        ]
    } else {
        // nss_wrapper: synthesize the entry only when the UID has none (keep-id),
        // via an LD_PRELOAD interposer over temp files naming the `morloc` user.
        let lib = crate::paths::CONTAINER_NSS_WRAPPER_LIB;
        let home = crate::paths::CONTAINER_HOME;
        vec![
            format!("if [ -f {lib} ] && ! getent passwd \"$(id -u)\" >/dev/null 2>&1; then"),
            "  _p=\"$(mktemp)\"; _g=\"$(mktemp)\"".to_string(),
            "  if [ -n \"$_p\" ] && [ -n \"$_g\" ]; then".to_string(),
            format!(
                "    printf \"morloc:x:%s:%s:morloc:{home}:/bin/bash\\n\" \"$(id -u)\" \"$(id -g)\" > \"$_p\""
            ),
            "    printf \"morloc:x:%s:\\n\" \"$(id -g)\" > \"$_g\"".to_string(),
            format!(
                "    export LD_PRELOAD={lib} NSS_WRAPPER_PASSWD=\"$_p\" NSS_WRAPPER_GROUP=\"$_g\" USER=morloc LOGNAME=morloc"
            ),
            "  fi".to_string(),
            "fi".to_string(),
        ]
    }
}

/// The `RUN` that writes the activation wrapper: `#!/bin/bash`, the identity
/// lines, the activation lines, `exec "$@"`. Lines are emitted through a
/// single-quoted `printf`, so none may contain a single quote.
fn activation_script(identity: &[String], activation: &[String]) -> String {
    let script_lines: String = identity
        .iter()
        .chain(activation.iter())
        .map(|l| format!(" '{l}'"))
        .collect();
    format!(
        "RUN printf '%s\\n' '#!/bin/bash'{script_lines} 'exec \"$@\"' > {ACTIVATE_WRAPPER} && chmod +x {ACTIVATE_WRAPPER}\n"
    )
}

/// Render the Dockerfile text. Deterministic for a given input.
pub fn generate_dockerfile(input: &DockerfileInput) -> String {
    let mut out = String::new();
    out.push_str(&format!("FROM {}\n", input.base_image));
    out.push_str("ENV DEBIAN_FRONTEND=noninteractive\n");
    out.push('\n');

    // Copy the corporate CA in before any network RUN; it is registered into the
    // trust store at the apt step below. (Both tested bases' apt mirrors are
    // plain http, so apt-get update itself needs no CA.)
    if let Some(cert_file) = input.cert_file {
        out.push_str("# Corporate CA bundle (trusted before any network fetch)\n");
        out.push_str(&format!(
            "COPY {cert_file} /usr/local/share/ca-certificates/morloc-corp.crt\n\n"
        ));
    }

    // Base tools needed to bootstrap the image before the conda env exists: curl
    // for the pixi installer, CA certs for TLS. Everything else (compilers, git,
    // language runtimes) comes from the pixi-solved conda env, so the base stays
    // minimal. Plus any container-only system packages conda cannot provide.
    // libnss-wrapper is installed so the entrypoint can synthesize a passwd/group
    // entry for the host UID under `--userns=keep-id` (which has no /etc/passwd
    // entry of its own). Its real .so path is arch-dependent, so symlink it to a
    // fixed location the entrypoint can reference.
    out.push_str(&apt_block(input.extras, input.cert_file.is_some(), input.dev, true));

    // Morloc syntax highlighting for the editors above, staged into the build
    // context by shellinit::stage_editor_files.
    out.push_str("# Morloc syntax files for vim and nano\n");
    out.push_str(&format!("COPY {}/ /\n\n", crate::shellinit::EDITOR_CONTEXT_DIR));

    // Point the CA env vars at the merged system bundle so later RUNs and runtime
    // processes trust the corporate CA. The bundle includes the public roots, so
    // this cannot break public HTTPS.
    if input.cert_file.is_some() {
        out.push_str("# Trust the corporate CA across the toolchain\n");
        out.push_str("ENV");
        for var in crate::cert::CERT_ENV_VARS {
            out.push_str(&format!(" {var}={}", crate::cert::CONTAINER_CA_BUNDLE));
        }
        out.push('\n');
        out.push('\n');
    }

    // Env-owned container identity. Under `--userns=keep-id` the container runs as
    // the host UID, so the base image's preinstalled user is neither the process
    // owner nor a useful home. Give the env a stable HOME (`CONTAINER_HOME`) that
    // symlinks into the mounted, writable state root, so dotfiles/caches persist.
    out.push_str("# Env-owned home (symlink into the mounted state root)\n");
    out.push_str(&format!(
        "RUN mkdir -p /home && ln -sfn {}/home {}\n\n",
        crate::paths::CONTAINER_MORLOC_STATE,
        crate::paths::CONTAINER_HOME
    ));

    // The heavy (ubuntu) base ships a preinstalled UID/GID-1000 `ubuntu` user that
    // collides with a host UID of 1000 under keep-id. Reclaim it so the env owns
    // that id. Harmless if already absent. (The slim debian base has no such user.)
    if input.base_image.contains("ubuntu") {
        out.push_str("# Reclaim UID/GID 1000 from the preinstalled base user\n");
        out.push_str(
            "RUN userdel -r ubuntu 2>/dev/null || true; groupdel ubuntu 2>/dev/null || true\n\n",
        );
    }

    // Script-provisioned languages (e.g. futhark): their upstream binary is not on
    // conda-forge, so run the committed install.sh (staged into the build context)
    // against the base OS. Runs as root at build; the script does its own apt.
    for lang in input.lang_installs {
        out.push_str(&format!("# {lang}: provisioned by binders/{lang}/install.sh\n"));
        out.push_str(&format!("COPY install-{lang}.sh /tmp/morloc-install-{lang}.sh\n"));
        out.push_str(&format!(
            "RUN bash /tmp/morloc-install-{lang}.sh && rm /tmp/morloc-install-{lang}.sh\n\n"
        ));
    }

    // Pinned pixi (the conda package manager).
    out.push_str("# Pinned pixi (conda package manager)\n");
    out.push_str("ENV PIXI_HOME=/opt/pixi\n");
    out.push_str("ENV PATH=\"/opt/pixi/bin:${PATH}\"\n");
    // The `test -x` is load-bearing, not belt-and-braces: a failed download pipes
    // an EMPTY script into bash, which exits 0 and commits an image with no pixi.
    // Without the check the build "succeeds" and the missing binary only surfaces
    // when the environment is materialized.
    out.push_str(&format!(
        "RUN curl -fsSL https://pixi.sh/install.sh | PIXI_VERSION=v{} bash \\\n  && test -x {}\n",
        input.pixi_version,
        crate::paths::CONTAINER_PIXI_BIN
    ));
    out.push('\n');

    // The prebuilt morloc COMPILER + the Rust SOURCE, supplied via the build
    // context. `morloc init` (below) builds libmorloc.so + morloc-nexus from that
    // source with the pixi toolchain, so the runtime is ABI-coherent with the
    // pools. The COPY destination is shared with the run-side PATH
    // (paths::container_path), so it comes from one constant, not a literal.
    //
    // Dev envs skip the COPY + baked MORLOC_RUNTIME_DIR: the developer builds the
    // compiler from their own source checkout and installs it into
    // CONTAINER_RUNTIME_BIN (a mount, not a baked layer), setting MORLOC_RUNTIME_DIR
    // to point at that checkout themselves. Only the PATH entry is kept here, so
    // the built compiler is found.
    let runtime_bin = crate::paths::CONTAINER_RUNTIME_BIN;
    if input.dev {
        out.push_str("# morloc compiler + rust source are built from a source tree\n");
    } else {
        out.push_str("# morloc compiler + rust source (from the build context)\n");
        out.push_str(&format!("COPY runtime/ {runtime_bin}/\n"));
        // COPY bakes the tree root-owned, but the container runs as the host UID
        // (keep-id) and `morloc init` builds libmorloc from this source with cargo,
        // which writes Cargo.lock next to the workspace manifest. Make the Rust
        // source world-writable so that in-place write succeeds (target-dir and
        // CARGO_HOME already point at the writable state mount).
        let src = crate::provision::runtime_src_dir(std::path::Path::new(runtime_bin));
        let src = src.display();
        out.push_str(&format!("RUN chmod -R a+rwX {src}\n"));
        out.push_str(&format!("ENV {}={src}\n", crate::envvars::RUNTIME_DIR));
    }
    // Both variants put the compiler dir on PATH (baked COPY dest, or a mount).
    out.push_str(&format!("ENV PATH=\"{runtime_bin}:${{PATH}}\"\n"));
    out.push('\n');

    // Mount points for the engine volumes carrying the solved conda prefix and the
    // shared package cache. They must exist in the image and be writable by a
    // non-root user: an engine initializes a fresh volume from the image directory
    // underneath it, ownership and mode included, and every container runs as the
    // host UID rather than root, which no `chown` here can know. Same reasoning as
    // the Rust source tree above.
    let prefix_mount = format!("{}/.pixi", crate::paths::CONTAINER_PIXI_DIR);
    let cache_mount = crate::paths::CONTAINER_PIXI_CACHE;
    out.push_str("# Mount points for the conda prefix + package cache volumes\n");
    out.push_str(&format!(
        "RUN mkdir -p {prefix_mount} {cache_mount} && chmod 1777 {prefix_mount} {cache_mount}\n\n"
    ));

    if input.dev {
        // Bake the Haskell toolchain (ghcup + stack) into the dev image, so
        // `stack`/`ghc` are on PATH in an interactive dev shell -- a dev env is a
        // place to build/edit/rebuild the compiler, not just run a prebuilt one
        // (mirrors the project's reference dev container). GHC itself is NOT baked:
        // `stack setup` fetches the exact version stack.yaml pins into
        // `$HOME/.stack` (host-mounted), so it persists and stays authoritative.
        // MINIMAL installs ghcup only; the second step adds a current stack.
        let ghcup_bin = crate::paths::CONTAINER_GHCUP_BIN;
        out.push_str("# Haskell toolchain (ghcup + stack) to build the compiler from source\n");
        out.push_str("ENV GHCUP_INSTALL_BASE_PREFIX=/opt BOOTSTRAP_HASKELL_NONINTERACTIVE=1 BOOTSTRAP_HASKELL_MINIMAL=1\n");
        out.push_str("RUN curl --proto '=https' --tlsv1.2 -sSf https://get-ghcup.haskell.org | sh \\\n");
        out.push_str(&format!("  && {ghcup_bin}/ghcup install stack --set \\\n"));
        // Carve the Haskell build onto the native toolchain. Every container
        // process runs conda-active (the ENTRYPOINT sources conda's activate.d so
        // pool builds get $CC/$AR), which exports CC=x86_64-conda-linux-gnu-cc plus
        // conda CFLAGS/LDFLAGS/CONDA_BUILD_SYSROOT. If `stack setup` runs in that
        // env, GHC bakes conda's sysroot-wrapped cc/ld into its settings and later
        // fails to load Template Haskell objects (libc resolves to a nonexistent
        // /lib64/libc.so.6). Two independent channels leak the conda toolchain into
        // a build -- GHC's baked settings AND the ambient $CC that Configure and
        // custom-Setup.hs packages read directly -- so overriding only GHC's -pgm*
        // is insufficient. Instead wrap `stack` so the WHOLE stack process tree
        // (stack -> ghc -> gcc/ld, and any configure child) sees the native
        // toolchain and no conda compiler env. The `-u` list clears every conda
        // channel that could still route a native-gcc compile through conda's tree
        // -- the compiler flags/sysroot AND the header/lib discovery paths
        // (CPATH/C_INCLUDE_PATH/CPLUS_INCLUDE_PATH/LIBRARY_PATH/LD_LIBRARY_PATH/
        // PKG_CONFIG_PATH/CMAKE_PREFIX_PATH); `env -u` on an unset var is a no-op,
        // so listing ones conda may not export is harmless. `-u` flags MUST precede
        // the NAME=VALUE assignments (GNU env stops option parsing at the first
        // assignment). Replacing ghcup's `stack` in place (rather than shadowing via
        // PATH) is robust: the run-time PATH is set by paths::container_path, which
        // orders /usr/local/bin AFTER the ghcup dir.
        //
        // Prepend /usr/bin so binutils tools Cabal discovers by PATH search rather
        // than env var (strip, ranlib) resolve to the native /usr/bin copies, not
        // the pixi env's. CC/CXX/AR/LD as env vars do NOT cover these: Cabal's
        // stripProgram/ranlibProgram are `simpleProgram` lookups with no env-var
        // channel, and container PATH puts the pixi bin first (paths::container_path
        // + the ENTRYPOINT's pixi shell-hook). Worse, Cabal freezes the resolved
        // path into setup-config at configure time, so a conda `strip` cached there
        // detonates as `posix_spawnp: does not exist` at the later `copy` step once
        // the mutable pixi env re-solves and that exact binary moves/vanishes.
        // Prepending /usr/bin makes configure cache the stable native path instead.
        out.push_str(&format!("  && mv {ghcup_bin}/stack {ghcup_bin}/stack.real \\\n"));
        out.push_str(&format!(
            "  && printf '#!/bin/sh\\nexec env -u LD_LIBRARY_PATH -u LIBRARY_PATH -u CPATH -u C_INCLUDE_PATH -u CPLUS_INCLUDE_PATH -u PKG_CONFIG_PATH -u CMAKE_PREFIX_PATH -u CFLAGS -u CXXFLAGS -u CPPFLAGS -u LDFLAGS -u CONDA_BUILD_SYSROOT PATH=/usr/bin:/bin:$PATH CC=/usr/bin/gcc CXX=/usr/bin/g++ AR=/usr/bin/ar LD=/usr/bin/ld {ghcup_bin}/stack.real \"$@\"\\n' > {ghcup_bin}/stack \\\n"
        ));
        out.push_str(&format!("  && chmod +x {ghcup_bin}/stack\n"));
        out.push_str(&format!("ENV PATH=\"{ghcup_bin}:${{PATH}}\"\n"));
        out.push('\n');

        // Passwordless sudo for the dev shell. The container runs as the host UID,
        // and setuid `sudo` must resolve it via getpwuid() -- but the loader strips
        // the entrypoint's LD_PRELOAD=nss_wrapper from setuid binaries, so sudo
        // cannot see the synthesized user. podman injects a real passwd entry for
        // the keep-id UID (named after the host user), but docker's `--user` leaves
        // it nameless; `libnss-extrausers` (a real NSS module, honored by setuid
        // tools) guarantees an entry on both: point nsswitch at it and have the
        // entrypoint write the UID into its world-writable file. The NOPASSWD rule
        // then targets ALL users, since that name varies by engine.
        let ex = crate::paths::CONTAINER_EXTRAUSERS_DIR;
        out.push_str("# Passwordless sudo for the dev shell (identity via libnss-extrausers)\n");
        out.push_str(
            "RUN sed -i -E '/^(passwd|group):/ s/$/ extrausers/' /etc/nsswitch.conf \\\n",
        );
        out.push_str(&format!(
            "  && install -d {ex} && : > {ex}/passwd && : > {ex}/group && chmod 0666 {ex}/passwd {ex}/group \\\n"
        ));
        // The NOPASSWD rule targets ALL users, not a fixed name: the runtime user
        // is named by whatever provides the passwd entry -- podman injects the host
        // username (e.g. `z`) under keep-id, docker's --user leaves it nameless
        // (resolved via extrausers as `morloc`) -- so a name-specific rule would
        // miss. A single-user throwaway dev container makes ALL the right scope.
        out.push_str(
            "  && printf 'Defaults env_keep += \"http_proxy https_proxy no_proxy HTTP_PROXY HTTPS_PROXY NO_PROXY\"\\nALL ALL=(ALL) NOPASSWD: ALL\\n' > /etc/sudoers.d/nopasswd \\\n",
        );
        out.push_str("  && chmod 0440 /etc/sudoers.d/nopasswd\n");
        out.push('\n');
    }

    // The conda env is NOT baked into the image: it is materialized into a
    // host-mounted /env at env setup and bind-mounted at run, so an in-container
    // `morloc make` can mutate it. This only puts that (mounted-at-run) toolchain
    // bin on PATH -- PATH is the load-bearing part of pixi activation, so language
    // runtimes resolve without re-activating.
    out.push_str("# Toolchain PATH (the conda env is mounted at /env at run time)\n");
    out.push_str(&format!(
        "ENV PATH=\"{}:${{PATH}}\"\n",
        crate::paths::CONTAINER_PIXI_ENV_BIN
    ));
    out.push('\n');

    // The morloc runtime shims (libmorloc.so, morloc-nexus, language bindings)
    // are built by `morloc init` into MORLOC_HOME at env-setup (a container step
    // that bind-mounts MORLOC_HOME), NOT baked here -- so they live in a
    // host-mounted, mutable dir, rebuildable if a dependency bumps the core
    // toolchain. This ENV points at that (mounted-at-run) prefix.
    out.push_str("# MORLOC_HOME (shims materialized into it at env setup, mounted at run)\n");
    out.push_str(&format!("ENV {}={}\n", crate::envvars::HOME, input.morloc_home));
    out.push('\n');
    out.push_str(&format!("WORKDIR {}\n", crate::paths::CONTAINER_WORK));
    out.push('\n');

    // Establish container identity for the host UID, then self-activate the conda
    // toolchain -- for EVERY container process (the interactive shell, `morloc
    // make`, and the cargo/cc-rs it spawns; see conda_activate_lines for how
    // activate.d is sourced). The pixi path is absolute because the run-time
    // PATH does not include /opt/pixi/bin. Both identity paths deliberately do NOT
    // set HOME -- HOME is supplied by the container run env (paths::oci_base_env) so
    // the interactive and served paths agree. Lines avoid single quotes so the
    // single-quote-wrapped printf emitter below reproduces them verbatim.
    //
    // Dev images run interactively as the host UID and need passwordless sudo:
    // setuid `sudo` resolves the UID through getpwuid, which honors real NSS
    // modules but never the LD_PRELOAD nss_wrapper, so dev writes the entry to
    // libnss-extrausers (its nsswitch source). Release images keep nss_wrapper.
    out.push_str("# Env identity + conda activation for every container process\n");
    out.push_str(&activation_script(
        &identity_block(input.dev),
        &conda_activate_lines(),
    ));
    out.push_str(&format!("ENTRYPOINT [\"{ACTIVATE_WRAPPER}\"]\n"));

    out
}

/// The shell lines that activate the mounted conda toolchain for a container
/// process: set CONDA_PREFIX and run pixi's shell-hook, which also sources the
/// conda activate.d scripts that export the $CC/$AR the pool builds require.
/// When the hook fails or does not source them, the scripts are sourced
/// directly, never both: a second pass would make each variable's backup its
/// first value. Shared by the image
/// ENTRYPOINT and the env-materialize step so the two cannot drift.
pub fn conda_activate_lines() -> [String; 2] {
    [
        container_prefix_export(),
        format!(
            "_morloc_hook=\"$({CONTAINER_PIXI_BIN} shell-hook --manifest-path {CONTAINER_PIXI_DIR}/pixi.toml --shell bash 2>/dev/null)\" || _morloc_hook=; eval \"$_morloc_hook\" || true; case \"$_morloc_hook\" in *{activate_d}*) ;; *) {loop} ;; esac; unset _morloc_hook",
            activate_d = morloc_deps::pixi::ACTIVATE_D,
            loop = activate_d_loop(),
        ),
    ]
}

fn container_prefix_export() -> String {
    format!("export CONDA_PREFIX={CONTAINER_PIXI_DIR}/.pixi/envs/default")
}

fn activate_d_loop() -> String {
    format!(
        "for f in \"$CONDA_PREFIX/{}\"*.sh; do [ -r \"$f\" ] && . \"$f\"; done",
        morloc_deps::pixi::ACTIVATE_D
    )
}

/// Activation for an image with no pixi: the prefix, and whatever
/// `activate.d` scripts survived the cut. PATH is baked by the image.
pub fn slim_activate_lines() -> [String; 2] {
    [container_prefix_export(), activate_d_loop()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_expected_dockerfile() {
        let extras = BuildExtras {
            system_packages: vec!["libgl1".to_string(), "graphviz".to_string()],
        };
        let input = DockerfileInput {
            base_image: "debian:bookworm-slim",
            pixi_version: "0.76.2",
            morloc_home: "/opt/morloc",
            extras: &extras,
            lang_installs: &[],
            dev: false,
            cert_file: None,
        };
        let got = generate_dockerfile(&input);
        let expected = "\
FROM debian:bookworm-slim
ENV DEBIAN_FRONTEND=noninteractive

# Base tools + build-extras (system packages conda cannot provide)
RUN apt-get update \\
 && apt-get install -y --no-install-recommends ca-certificates curl libnss-wrapper vim nano libgl1 graphviz \\
 && ln -sf \"$(dpkg -L libnss-wrapper | grep -m1 '/libnss_wrapper\\.so$')\" /usr/local/lib/morloc-nss-wrapper.so \\
 && rm -rf /var/lib/apt/lists/*

# Morloc syntax files for vim and nano
COPY editor/ /

# Env-owned home (symlink into the mounted state root)
RUN mkdir -p /home && ln -sfn /opt/morloc-state/home /home/morloc

# Pinned pixi (conda package manager)
ENV PIXI_HOME=/opt/pixi
ENV PATH=\"/opt/pixi/bin:${PATH}\"
RUN curl -fsSL https://pixi.sh/install.sh | PIXI_VERSION=v0.76.2 bash \\
  && test -x /opt/pixi/bin/pixi

# morloc compiler + rust source (from the build context)
COPY runtime/ /opt/morloc-runtime/
RUN chmod -R a+rwX /opt/morloc-runtime/runtime
ENV MORLOC_RUNTIME_DIR=/opt/morloc-runtime/runtime
ENV PATH=\"/opt/morloc-runtime:${PATH}\"

# Mount points for the conda prefix + package cache volumes
RUN mkdir -p /env/.pixi /opt/morloc-pixi-cache && chmod 1777 /env/.pixi /opt/morloc-pixi-cache

# Toolchain PATH (the conda env is mounted at /env at run time)
ENV PATH=\"/env/.pixi/envs/default/bin:${PATH}\"

# MORLOC_HOME (shims materialized into it at env setup, mounted at run)
ENV MORLOC_HOME=/opt/morloc

WORKDIR /work

# Env identity + conda activation for every container process
RUN printf '%s\\n' '#!/bin/bash' 'if [ -f /usr/local/lib/morloc-nss-wrapper.so ] && ! getent passwd \"$(id -u)\" >/dev/null 2>&1; then' '  _p=\"$(mktemp)\"; _g=\"$(mktemp)\"' '  if [ -n \"$_p\" ] && [ -n \"$_g\" ]; then' '    printf \"morloc:x:%s:%s:morloc:/home/morloc:/bin/bash\\n\" \"$(id -u)\" \"$(id -g)\" > \"$_p\"' '    printf \"morloc:x:%s:\\n\" \"$(id -g)\" > \"$_g\"' '    export LD_PRELOAD=/usr/local/lib/morloc-nss-wrapper.so NSS_WRAPPER_PASSWD=\"$_p\" NSS_WRAPPER_GROUP=\"$_g\" USER=morloc LOGNAME=morloc' '  fi' 'fi' 'export CONDA_PREFIX=/env/.pixi/envs/default' '_morloc_hook=\"$(/opt/pixi/bin/pixi shell-hook --manifest-path /env/pixi.toml --shell bash 2>/dev/null)\" || _morloc_hook=; eval \"$_morloc_hook\" || true; case \"$_morloc_hook\" in *etc/conda/activate.d/*) ;; *) for f in \"$CONDA_PREFIX/etc/conda/activate.d/\"*.sh; do [ -r \"$f\" ] && . \"$f\"; done ;; esac; unset _morloc_hook' 'exec \"$@\"' > /usr/local/bin/morloc-activate && chmod +x /usr/local/bin/morloc-activate
ENTRYPOINT [\"/usr/local/bin/morloc-activate\"]
";
        assert_eq!(got, expected);
    }

    fn deploy(cmd: &[&str], optional: &[&str], healthcheck: bool) -> String {
        let cmd: Vec<String> = cmd.iter().map(|s| s.to_string()).collect();
        let optional: Vec<String> = optional.iter().map(|s| s.to_string()).collect();
        generate_deploy_dockerfile(&DeployDockerfileInput {
            base_image: "localhost/morloc-env:latest",
            cmd: &cmd,
            optional_state: &optional,
            http_port: 8080,
            healthcheck,
            labels: &[("morloc.environment".to_string(), "dev".to_string())],
        })
    }

    /// The router invocation a served environment produces, abbreviated.
    const SERVE_CMD: [&str; 4] = ["morloc-nexus", "router", "--mcp", "dna"];

    #[test]
    fn a_deployment_image_carries_the_runtime_and_installs_the_toolchain() {
        // The two halves an environment keeps outside its image. Without the
        // first there is no nexus to run; without the second no interpreter to
        // run a pool.
        let df = deploy(&SERVE_CMD, &[], false);
        assert!(df.contains("COPY runtime/ /opt/morloc/"), "{df}");
        assert!(df.contains("COPY pixi/ /env/"), "{df}");
        assert!(df.contains("install --locked --manifest-path /env/pixi.toml"), "{df}");
    }

    #[test]
    fn a_deployment_image_puts_the_runtime_binaries_on_path() {
        // In a pliable environment MORLOC_HOME is a mount that exists only at run
        // time, so the base image has no reason to put it on PATH. A deployment
        // image bakes it, and must say so or it has no `morloc-nexus`.
        let df = deploy(&SERVE_CMD, &[], false);
        assert!(df.contains("ENV PATH=\"/opt/morloc/bin:${PATH}\""), "{df}");
        assert!(df.contains("ENV MORLOC_STATE=/opt/morloc-state"), "{df}");
    }

    /// FRZ-6: a command argument is one exec-form element whatever it holds;
    /// a quote cannot add an argument and a newline cannot add an instruction.
    #[test]
    fn a_command_argument_stays_one_element() {
        let evil = "x\", \"--eval-allow-no-auth";
        let nl = "y\nRUN touch /pwned";
        for df in [deploy(&["morloc-nexus", evil, nl], &[], false), slim(&["morloc-nexus", evil, nl], None, "debian")] {
            let line = df.lines().find(|l| l.starts_with("CMD [")).unwrap();
            let parsed: Vec<String> = serde_json::from_str(&line["CMD ".len()..]).unwrap();
            assert_eq!(parsed, vec!["morloc-nexus", evil, nl], "{line}");
            assert!(!df.lines().any(|l| l.starts_with("RUN touch")), "{df}");
        }
    }

    #[test]
    fn a_deployment_image_serves_by_default_and_stays_a_command_line() {
        // One image, both interfaces: the entrypoint activates the toolchain and
        // nothing else, so overriding the command runs a program's own CLI.
        let df = deploy(&SERVE_CMD, &[], false);
        assert!(df.contains(&format!("ENTRYPOINT [\"{ACTIVATE_WRAPPER}\"]")), "{df}");
        assert!(
            df.contains("CMD [\"morloc-nexus\", \"router\", \"--mcp\", \"dna\"]"),
            "{df}"
        );
    }

    #[test]
    fn an_environment_with_no_views_yields_a_command_line_image() {
        // Freezing for distribution as a command line is a real use, and an
        // image with no exposed set must not invent one: a default command that
        // served whatever was installed would publish it by accident.
        let df = deploy(&[], &[], false);
        assert!(df.contains(&format!("ENTRYPOINT [\"{ACTIVATE_WRAPPER}\"]")), "{df}");
        assert!(!df.contains("CMD ["), "{df}");
        // It is still a complete image: runtime, toolchain and programs.
        assert!(df.contains("COPY runtime/ /opt/morloc/"), "{df}");
        assert!(df.contains("COPY exe/ /opt/morloc-state/exe/"), "{df}");
    }

    #[test]
    fn optional_state_is_copied_only_when_the_artifact_has_it() {
        // A COPY of a path the archive lacks fails the build, so the generator
        // must be told what actually travelled.
        let bare = deploy(&SERVE_CMD, &[], false);
        assert!(!bare.contains("COPY fdb/"), "{bare}");
        assert!(bare.contains("COPY exe/ /opt/morloc-state/exe/"), "{bare}");

        let full = deploy(&SERVE_CMD, &["fdb", "modules"], false);
        assert!(full.contains("COPY fdb/ /opt/morloc-state/fdb/"), "{full}");
        assert!(full.contains("COPY modules/ /opt/morloc-state/modules/"), "{full}");
        assert!(!full.contains("COPY src/"), "{full}");
    }

    #[test]
    fn a_deployment_image_reproduces_the_environment_layout_exactly() {
        // Pools bake absolute paths at compile time -- a Python pool's search
        // path names <MORLOC_HOME>/opt and <MORLOC_STATE>/... as literals -- so
        // an image that moved either would break every pool it carries. These
        // are the same constants the pliable environment mounts at.
        let df = deploy(&SERVE_CMD, &["src", "modules"], false);
        let mh = crate::paths::CONTAINER_MORLOC_HOME;
        let state = crate::paths::CONTAINER_MORLOC_STATE;
        assert_ne!(mh, state, "the runtime and the state are distinct prefixes");
        assert!(df.contains(&format!("COPY runtime/ {mh}/")), "{df}");
        assert!(df.contains(&format!("COPY src/ {state}/src/")), "{df}");
        assert!(df.contains(&format!("COPY modules/ {state}/modules/")), "{df}");
        assert!(df.contains(&format!("ENV MORLOC_HOME={mh}")), "{df}");
        assert!(df.contains(&format!("ENV MORLOC_STATE={state}")), "{df}");
    }

    #[test]
    fn the_slim_image_leaves_out_the_editors() {
        let extras = BuildExtras::default();
        let env = generate_dockerfile(&DockerfileInput {
            base_image: "debian:bookworm-slim",
            pixi_version: "0.76.2",
            morloc_home: "/opt/morloc",
            extras: &extras,
            lang_installs: &[],
            dev: false,
            cert_file: None,
        });
        assert!(env.contains(" vim nano"), "{env}");
        assert!(env.contains("COPY editor/ /"), "{env}");
        let df = slim(&["morloc"], None, "debian:bookworm-slim");
        assert!(!df.contains(" vim") && !df.contains("COPY editor/"), "{df}");
    }

    #[test]
    fn a_deployment_image_has_a_writable_home() {
        // The base image makes $HOME a path under the state root. In a pliable
        // environment the state mount supplies it; here nothing does, and a
        // dangling HOME fails any pool that touches it.
        let df = deploy(&SERVE_CMD, &[], false);
        assert!(df.contains("mkdir -p /opt/morloc-state/home"), "{df}");
        assert!(df.contains("chmod 1777 /opt/morloc-state/home"), "{df}");
    }

    #[test]
    fn expensive_layers_come_before_volatile_ones() {
        // Solving the toolchain is minutes and its inputs move rarely; the
        // programs are seconds and move every build. Emitting them the other way
        // round makes an ordinary rebuild reinstall conda for nothing.
        let df = deploy(&SERVE_CMD, &["fdb"], false);
        let at = |needle: &str| df.find(needle).unwrap_or_else(|| panic!("missing: {needle}\n{df}"));
        assert!(at("COPY pixi/") < at("install --locked"));
        assert!(at("install --locked") < at("COPY runtime/"));
        assert!(at("COPY runtime/") < at("COPY exe/"));
        assert!(at("COPY exe/") < at("COPY fdb/"));
        // Metadata that changes with the exposed set comes last of all.
        assert!(at("COPY fdb/") < at("CMD ["));
    }

    #[test]
    fn a_label_value_cannot_break_out_of_its_instruction() {
        // Label values are free text: a module synopsis, a list of names. An
        // unescaped quote would end the instruction early and produce a
        // Dockerfile that fails to parse, or parses as something else.
        let labels = [(
            "morloc.note".to_string(),
            "a \"quoted\" thing\nand a newline".to_string(),
        )];
        let df = generate_deploy_dockerfile(&DeployDockerfileInput {
            base_image: "img:1",
            cmd: &[],
            optional_state: &[],
            http_port: 8080,
            healthcheck: false,
            labels: &labels,
        });
        let line = df
            .lines()
            .find(|l| l.starts_with("LABEL morloc.note="))
            .expect("the label line");
        assert_eq!(line, r#"LABEL morloc.note="a \"quoted\" thing and a newline""#);
    }

    fn slim(cmd: &[&str], cert: Option<&str>, base: &str) -> String {
        let cmd: Vec<String> = cmd.iter().map(|s| s.to_string()).collect();
        let extras = BuildExtras { system_packages: vec!["libgl1".to_string()] };
        generate_slim_dockerfile(&SlimDockerfileInput {
            env_image: "localhost/morloc-env:latest",
            base_image: base,
            extras: &extras,
            cert_file: cert,
            cmd: &cmd,
            optional_state: &["src".to_string()],
            http_port: 8080,
            labels: &[("morloc.flavor".to_string(), "slim".to_string())],
            healthcheck: false,
        })
    }

    /// The cut happens in a stage the final image does not inherit, so the
    /// deleted bytes are gone rather than hidden under a later layer.
    #[test]
    fn a_slim_image_cuts_in_one_stage_and_copies_survivors_into_another() {
        let df = slim(&SERVE_CMD, None, "docker.io/library/debian:bookworm-slim");
        let at = |needle: &str| df.find(needle).unwrap_or_else(|| panic!("missing: {needle}\n{df}"));
        assert!(df.starts_with("# Auto-generated by mim; do not edit\n# Stage 1"), "{df}");
        assert!(df.contains("FROM localhost/morloc-env:latest AS toolchain"), "{df}");
        assert!(at("install --locked") < at("xargs -0 -r rm -f"));
        assert!(at("xargs -0 -r rm -f") < at("FROM docker.io/library/debian:bookworm-slim"));
        assert!(df.contains("COPY --from=toolchain /env/ /env/"), "{df}");
        assert!(!df.contains("/opt/morloc-runtime"), "{df}");
        assert!(!df.contains("pixi.sh/install.sh"), "{df}");
    }

    /// A record the list names but the prefix lacks means the list was
    /// computed against a different solve; deleting on it would be guessing.
    #[test]
    fn a_slim_image_checks_the_prune_list_against_the_installed_records() {
        let df = slim(&SERVE_CMD, None, "debian:bookworm-slim");
        let at = |needle: &str| df.find(needle).unwrap_or_else(|| panic!("missing: {needle}\n{df}"));
        assert!(df.contains(&format!("COPY {PRUNE_RECORDS} {PRUNE_FILES} /tmp/")), "{df}");
        assert!(df.contains("test -f \"conda-meta/$rec\""), "{df}");
        assert!(at("test -f \"conda-meta/$rec\"") < at("xargs -0 -r rm -f"));
    }

    /// The layout the pools were compiled against, unchanged; the system
    /// packages the environment declared, installed again; no pixi, so PATH
    /// is a fact of the image rather than a shell hook's output.
    #[test]
    fn a_slim_image_keeps_the_layout_and_bakes_the_environment() {
        let df = slim(&SERVE_CMD, None, "debian:bookworm-slim");
        assert!(df.contains("COPY runtime/ /opt/morloc/"), "{df}");
        assert!(df.contains("COPY exe/ /opt/morloc-state/exe/"), "{df}");
        assert!(df.contains("COPY src/ /opt/morloc-state/src/"), "{df}");
        assert!(df.contains("ENV PATH=\"/opt/morloc/bin:/env/.pixi/envs/default/bin:"), "{df}");
        assert!(df.contains("ENV CONDA_PREFIX=/env/.pixi/envs/default"), "{df}");
        assert!(df.contains("ENV HOME=/home/morloc"), "{df}");
        assert!(df.contains("chmod 1777 /opt/morloc-state/home /opt/morloc-state/logs"), "{df}");
        assert!(df.contains("libnss-wrapper libgl1"), "{df}");
        assert!(!df.contains("shell-hook"), "{df}");
        assert!(df.contains("activate.d"), "{df}");
        assert!(df.contains("CMD [\"morloc-nexus\", \"router\", \"--mcp\", \"dna\"]"), "{df}");
        assert!(!slim(&[], None, "debian:bookworm-slim").contains("CMD ["));
    }

    #[test]
    fn a_slim_image_trusts_the_corporate_ca_like_the_environment() {
        let df = slim(&SERVE_CMD, Some("certs/corp.pem"), "debian:bookworm-slim");
        assert!(df.contains("COPY certs/corp.pem /usr/local/share/ca-certificates/morloc-corp.crt"), "{df}");
        assert!(df.contains("update-ca-certificates"), "{df}");
        assert!(df.contains("SSL_CERT_FILE="), "{df}");
        assert!(!slim(&SERVE_CMD, None, "debian:bookworm-slim").contains("update-ca-certificates"));
    }

    #[test]
    fn a_slim_image_on_ubuntu_reclaims_the_base_user() {
        assert!(slim(&SERVE_CMD, None, "docker.io/library/ubuntu:24.04").contains("userdel -r ubuntu"));
        assert!(!slim(&SERVE_CMD, None, "debian:bookworm-slim").contains("userdel"));
    }

    /// Both deployment images bake HOME: an engine gives a user with no
    /// passwd entry `HOME=/`, and the nexus cache lands wherever HOME points.
    #[test]
    fn deployment_images_bake_home_and_a_writable_log_dir() {
        let df = deploy(&SERVE_CMD, &[], false);
        assert!(df.contains("ENV HOME=/home/morloc"), "{df}");
        assert!(df.contains("/opt/morloc-state/logs"), "{df}");
    }

    #[test]
    fn the_healthcheck_is_emitted_only_when_asked() {
        assert!(deploy(&SERVE_CMD, &[], true).contains("HEALTHCHECK"));
        assert!(!deploy(&SERVE_CMD, &[], false).contains("HEALTHCHECK"));
    }

    #[test]
    fn volume_mount_points_exist_and_are_writable_without_root() {
        // An engine seeds a fresh volume from the image directory beneath it,
        // ownership and mode included. Every container runs as the host UID, whose
        // value the image cannot know, so these must be group/other-writable or the
        // first `pixi install` dies on EACCES.
        for dev in [false, true] {
            let df = generate_dockerfile(&DockerfileInput {
                base_image: "debian:bookworm-slim",
                pixi_version: "0.76.2",
                morloc_home: "/opt/morloc",
                extras: &BuildExtras::default(),
                lang_installs: &[],
                dev,
                cert_file: None,
            });
            assert!(
                df.contains("mkdir -p /env/.pixi /opt/morloc-pixi-cache && chmod 1777"),
                "dev={dev}: {df}"
            );
        }
    }

    #[test]
    fn pixi_install_step_verifies_the_binary_landed() {
        // `curl ... | bash` cannot fail the build on its own: a failed download
        // feeds bash an empty script, which exits 0 and commits an image with no
        // pixi -- the failure then surfaces much later, at materialization.
        let input = DockerfileInput {
            base_image: "debian:bookworm-slim",
            pixi_version: "0.76.2",
            morloc_home: "/opt/morloc",
            extras: &BuildExtras::default(),
            lang_installs: &[],
            dev: false,
            cert_file: None,
        };
        let got = generate_dockerfile(&input);
        // The step is a line-continued RUN, so take it up to the blank line.
        let at = got.find("pixi.sh/install.sh").expect("a pixi install step");
        let step = &got[at..got[at..].find("\n\n").map(|e| at + e).unwrap_or(got.len())];
        assert!(
            step.contains(&format!("test -x {}", crate::paths::CONTAINER_PIXI_BIN)),
            "pixi install must be verified in the same RUN: {step}"
        );
    }

    #[test]
    fn no_extra_packages_still_installs_base_tools() {
        let extras = BuildExtras::default();
        let input = DockerfileInput {
            base_image: "debian:bookworm-slim",
            pixi_version: "0.76.2",
            morloc_home: "/opt/morloc",
            extras: &extras,
            lang_installs: &[],
            dev: false,
            cert_file: None,
        };
        let got = generate_dockerfile(&input);
        assert!(got.contains("ca-certificates curl libnss-wrapper vim nano \\"));
        assert!(!got.contains("  \\")); // no dangling double space before continuation
    }

    #[test]
    fn lang_install_scripts_are_copied_and_run() {
        let extras = BuildExtras::default();
        let installs = vec!["futhark".to_string()];
        let input = DockerfileInput {
            base_image: "debian:bookworm-slim",
            pixi_version: "0.76.2",
            morloc_home: "/opt/morloc",
            extras: &extras,
            lang_installs: &installs,
            dev: false,
            cert_file: None,
        };
        let got = generate_dockerfile(&input);
        assert!(got.contains("COPY install-futhark.sh /tmp/morloc-install-futhark.sh"));
        assert!(got.contains("RUN bash /tmp/morloc-install-futhark.sh"));
        // Installed against the base OS, before the pixi install.
        let install_at = got.find("morloc-install-futhark.sh").unwrap();
        let pixi_at = got.find("pixi.sh/install.sh").unwrap();
        assert!(install_at < pixi_at);
    }

    /// `morloc init` writes beside the runtime source, so the step that makes
    /// it writable names the directory init is pointed at, and both name where
    /// the staged release keeps that source.
    #[test]
    fn the_runtime_source_made_writable_is_the_one_init_builds() {
        let extras = BuildExtras::default();
        let input = DockerfileInput {
            base_image: "debian:bookworm-slim",
            pixi_version: "0.76.2",
            morloc_home: "/opt/morloc",
            extras: &extras,
            lang_installs: &[],
            dev: false,
            cert_file: None,
        };
        let got = generate_dockerfile(&input);
        let src = crate::provision::runtime_src_dir(std::path::Path::new(crate::paths::CONTAINER_RUNTIME_BIN));
        let src = src.display();
        assert!(got.contains(&format!("RUN chmod -R a+rwX {src}\n")), "{got}");
        assert!(got.contains(&format!("ENV MORLOC_RUNTIME_DIR={src}\n")), "{got}");
    }

    #[test]
    fn dev_dockerfile_omits_copy_runtime() {
        let extras = BuildExtras::default();
        let input = DockerfileInput {
            base_image: "debian:bookworm-slim",
            pixi_version: "0.76.2",
            morloc_home: "/opt/morloc",
            extras: &extras,
            lang_installs: &[],
            dev: true,
            cert_file: None,
        };
        let got = generate_dockerfile(&input);
        // Nothing is baked in: the compiler is built from a source tree.
        assert!(!got.contains("COPY runtime/"));
        assert!(!got.contains("ENV MORLOC_RUNTIME_DIR="));
        // But CONTAINER_RUNTIME_BIN (a mount target) is still on PATH.
        assert!(got.contains(&format!("ENV PATH=\"{}:", crate::paths::CONTAINER_RUNTIME_BIN)));
    }

    #[test]
    fn dev_dockerfile_installs_native_toolchain_and_stack_shim() {
        let extras = BuildExtras::default();
        let ghcup_bin = crate::paths::CONTAINER_GHCUP_BIN;
        let dev = DockerfileInput {
            base_image: "ubuntu:24.04",
            pixi_version: "0.76.2",
            morloc_home: "/opt/morloc",
            extras: &extras,
            lang_installs: &[],
            dev: true,
            cert_file: None,
        };
        let got = generate_dockerfile(&dev);
        // The native GNU toolchain + GHC build deps are apt-installed (a dev env
        // builds the Haskell compiler; conda's sysroot-wrapped cc/ld would make GHC
        // seek a nonexistent /lib64/libc.so.6 at Template Haskell load time).
        assert!(got.contains("build-essential"));
        assert!(got.contains("libgmp-dev"));
        // `stack` is wrapped so the whole stack->ghc->gcc/ld tree runs on the native
        // toolchain, with conda's compiler env carved out.
        assert!(got.contains(&format!("mv {ghcup_bin}/stack {ghcup_bin}/stack.real")));
        assert!(got.contains("CC=/usr/bin/gcc"));
        assert!(got.contains("-u CONDA_BUILD_SYSROOT"));
        // /usr/bin is prepended so Cabal's PATH-discovered binutils tools (strip,
        // ranlib) resolve to the native copies rather than the mutable pixi env's.
        assert!(got.contains("PATH=/usr/bin:/bin:$PATH"));
        assert!(got.contains(&format!("{ghcup_bin}/stack.real \"$@\"")));

        // A release (non-dev) image ships a prebuilt compiler, so it gets neither
        // the Haskell build toolchain nor the stack shim.
        let release = DockerfileInput {
            dev: false,
            ..dev
        };
        let got = generate_dockerfile(&release);
        assert!(!got.contains("build-essential"));
        assert!(!got.contains("stack.real"));
    }

    #[test]
    fn dev_dockerfile_enables_passwordless_sudo() {
        let extras = BuildExtras::default();
        let ex = crate::paths::CONTAINER_EXTRAUSERS_DIR;
        let dev = DockerfileInput {
            base_image: "ubuntu:24.04",
            pixi_version: "0.76.2",
            morloc_home: "/opt/morloc",
            extras: &extras,
            lang_installs: &[],
            dev: true,
            cert_file: None,
        };
        let got = generate_dockerfile(&dev);
        // sudo + a real NSS module (setuid sudo cannot see the LD_PRELOAD nss_wrapper).
        assert!(got.contains("sudo libnss-extrausers"));
        assert!(got.contains("/etc/nsswitch.conf"));
        // Rule targets ALL users, not a fixed name (the runtime user may be named
        // by podman's passwd injection rather than extrausers).
        assert!(got.contains("ALL ALL=(ALL) NOPASSWD: ALL"));
        // The dev entrypoint resolves identity via extrausers, not nss_wrapper.
        assert!(got.contains(&format!(">> {ex}/passwd")));
        assert!(!got.contains("LD_PRELOAD="));

        // Release images keep nss_wrapper and get no sudo/extrausers.
        let release = DockerfileInput {
            dev: false,
            ..dev
        };
        let got = generate_dockerfile(&release);
        assert!(!got.contains("libnss-extrausers"));
        assert!(!got.contains("NOPASSWD"));
        assert!(got.contains("LD_PRELOAD="));
    }

    #[test]
    fn env_owned_identity_is_baked() {
        let extras = BuildExtras::default();
        let input = DockerfileInput {
            base_image: "debian:bookworm-slim",
            pixi_version: "0.76.2",
            morloc_home: "/opt/morloc",
            extras: &extras,
            lang_installs: &[],
            dev: false,
            cert_file: None,
        };
        let got = generate_dockerfile(&input);
        // nss_wrapper installed and symlinked to the fixed entrypoint path.
        assert!(got.contains("libnss-wrapper"));
        assert!(got.contains(crate::paths::CONTAINER_NSS_WRAPPER_LIB));
        // Env-owned home symlinks into the mounted state root.
        assert!(got.contains(&format!(
            "ln -sfn {}/home {}",
            crate::paths::CONTAINER_MORLOC_STATE,
            crate::paths::CONTAINER_HOME
        )));
        // Entrypoint synthesizes the passwd entry but must NOT set HOME (that comes
        // from the container run env).
        assert!(got.contains("NSS_WRAPPER_PASSWD"));
        assert!(got.contains("USER=morloc LOGNAME=morloc"));
        assert!(!got.contains("export HOME="));
        // The slim debian base has no preinstalled `ubuntu` user to reclaim.
        assert!(!got.contains("userdel -r ubuntu"));
    }

    #[test]
    fn heavy_base_reclaims_ubuntu_user() {
        let extras = BuildExtras::default();
        let input = DockerfileInput {
            base_image: "ubuntu:24.04",
            pixi_version: "0.76.2",
            morloc_home: "/opt/morloc",
            extras: &extras,
            lang_installs: &[],
            dev: false,
            cert_file: None,
        };
        let got = generate_dockerfile(&input);
        assert!(got.contains("userdel -r ubuntu 2>/dev/null || true"));
        assert!(got.contains("groupdel ubuntu 2>/dev/null || true"));
    }

    #[test]
    fn cert_bundle_is_copied_and_trusted_before_network() {
        let extras = BuildExtras::default();
        let input = DockerfileInput {
            base_image: "debian:bookworm-slim",
            pixi_version: "0.76.2",
            morloc_home: "/opt/morloc",
            extras: &extras,
            lang_installs: &[],
            dev: false,
            cert_file: Some("certs/corp.pem"),
        };
        let got = generate_dockerfile(&input);
        assert!(got.contains("COPY certs/corp.pem /usr/local/share/ca-certificates/morloc-corp.crt"));
        assert!(got.contains("&& update-ca-certificates"));
        assert!(got.contains(&format!(
            "SSL_CERT_FILE={}",
            crate::cert::CONTAINER_CA_BUNDLE
        )));
        assert!(got.contains(&format!(
            "GIT_SSL_CAINFO={}",
            crate::cert::CONTAINER_CA_BUNDLE
        )));
        // cargo reads none of the other CA vars; without CARGO_HTTP_CAINFO its
        // crates.io fetch during the Rust runtime build can't trust the corp CA.
        assert!(got.contains(&format!(
            "CARGO_HTTP_CAINFO={}",
            crate::cert::CONTAINER_CA_BUNDLE
        )));
        // The CA must be trusted before the first network fetch (the pixi
        // installer), so the COPY and the trust ENV precede it.
        let copy_at = got.find("morloc-corp.crt").unwrap();
        let env_at = got.find("SSL_CERT_FILE=").unwrap();
        let pixi_at = got.find("pixi.sh/install.sh").unwrap();
        assert!(copy_at < pixi_at);
        assert!(env_at < pixi_at);
    }
}
