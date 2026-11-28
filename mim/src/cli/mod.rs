//! The command line: parsing arguments, prompting, and rendering results.

mod info;
mod render;
mod wizard;

use std::collections::HashSet;
use std::io::{self, IsTerminal, Write};
use std::process::{ExitCode, Stdio};

use clap::builder::styling::Style;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};

use crate::arch;
use crate::cert;
use crate::config as cfg;
use crate::container;
use crate::creating;
use crate::demos;
use crate::doctor;
use crate::dotfiles;
use crate::envagent;
use crate::environment;
use crate::envstore;
use crate::freeze;
use crate::hostprobe;
use crate::localdeps;
use crate::pixi;
use crate::runner;
use crate::serve;
use crate::types;
use crate::clean::clean_env;
use crate::cli::info::{
    annotate_missing, env_version_marker, info_dockerfile_path, info_env_exports, info_languages,
    info_runtimes,
};
use crate::cli::render::{
    print_http_mcp_config, print_views, report_newly_installed, report_rematerialized,
};
use crate::cli::wizard::{NewSessionInput, interactive_new_session};
use crate::config::install_env_flagfile;
use crate::container::check_docker_socket;
use crate::creating::{container_new_derived, container_new_dev, native_new};
use crate::dotfiles::apply_dotfiles;
use crate::environment::{
    check_system_write_access, configured_container_engine, images_in_use, images_to_remove,
    installed_program_names, require_env_writable, resolve_env_or_default,
};
use crate::envlock::adopted_env_lock;
use crate::error::{ManagerError, Result};
use crate::inputs::{
    SnapshotPlan, collect_env_vars, deposit_snapshot_files, deposited_snapshot_names,
    read_package_file, read_snapshot_files, remove_snapshot_files, validate_snapshot_removals,
};
use crate::materialize::{
    clear_materialized_marker, forget_agent_solve, gate_module_compat, rematerialize_env,
    reset_for_reinit, restore_pixi_files, snapshot_pixi_files,
};
use crate::paths::resolve_mount_home;
use crate::provision::{current_version_tag, require_current_version};
use crate::requirements::parse_lang_pins;
use crate::runner::exec_in_env;
use crate::runner::capture::capture_envspec;
use crate::runtime_source::resolve_local_runtime;
use crate::selinux::{SELinuxMode, detect_selinux};
use crate::serve::tail_file;
use crate::serve::eval::eval_against_serve;
use crate::serve::leader::sudo_hint;
use crate::serve::plan::{
    ServeOutcome, ServeRequest, find_free_host_port, refuse_serve_auth_vars, resolve_mcp_token,
    resolve_serve_spec, validate_allow_module,
};
use crate::serve::state::{
    env_serve_probe, find_running_serve_container, recorded_running_serves, require_not_serving, stop_by_handle, stop_serve,
};
use crate::types::{*};
use crate::refusal::{self, dev_is_local_scope_only, refuse, Requested, Setting, Substrate};

// ======================================================================
// CLI types
// ======================================================================

fn build_help_template() -> String {
    let b = Style::new().bold().render();
    let bu = Style::new().bold().underline().render();
    let r = "\x1b[0m"; // full ANSI reset

    format!(
        "\
{{name}} - {{about}}

{{usage-heading}} {{usage}}

{bu}Development{r}
  {b}new{r}        Build a new morloc environment
  {b}run{r}        Run a command in an environment
  {b}shell{r}      Open an interactive shell in an environment
  {b}demos{r}      Fetch curated example programs for a morloc version
  {b}ls{r}         List morloc environments
  {b}info{r}       Show configuration and installed environments
  {b}doctor{r}     Check environment health and diagnose issues
  {b}update{r}     Rebuild an environment (optionally move its morloc version)
  {b}modify{r}     Change an environment's settings (packages, home, default)
  {b}rm{r}         Remove a morloc environment
  {b}nuke{r}       Remove all morloc environments
  {b}clean{r}      Remove build caches and temporary files from an environment
  {b}env{r}        Report environment paths for build tooling

{bu}Serving{r}
  {b}install{r}    Build and install a module into an environment
  {b}view{r}       Choose which installed modules are served (MCP/API/eval)
  {b}start{r}      Serve an environment over the network
  {b}eval{r}       Evaluate a morloc expression against a running server
  {b}status{r}     List running servers
  {b}stop{r}       Stop a running server
  {b}logs{r}       Stream logs from a running server

{bu}Deployment{r}
  {b}freeze{r}     Freeze an environment into a deployment image

{bu}Options{r}
{{options}}"
    )
}

#[derive(Debug, Parser)]
#[command(name = "mim")]
#[command(about = "environment manager for Morloc")]
#[command(long_about = "Manage Morloc environments (native or containerized), their dependencies, servers, and deployment images")]
#[command(disable_version_flag = true)]
#[command(arg_required_else_help = true)]
#[command(hide_possible_values = true)]
#[command(term_width = 80)]
struct Cli {
    /// Print container commands to stderr before executing
    #[arg(short, long, global = true)]
    verbose: bool,

    /// Output machine-readable JSON instead of human-readable text
    #[arg(long, global = true)]
    json: bool,

    /// Print version and exit
    #[arg(long)]
    version: bool,

    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    // -- Development --
    /// Build a new morloc environment
    #[command(display_order = 1)]
    #[command(after_help = "\
Examples:
  mim new                                   # latest morloc, default backend
  mim new foo --lang py@3.12
  mim new bar --engine podman
  mim new x86 --engine docker --arch x86_64 # an image for x86 deployment hosts
  mim new --morloc-version 0.98.0           # names it `v0.98.0`
  mim new --morloc-version 0.98.0 --set-default
  mim new --wizard                          # prompt for every setting

Without a name, the environment is named after the requested version (`v0.98.0`,
or `latest`). Every setting has a default, so the bare command creates a usable
environment; pass `--wizard` to be prompted for each one instead.")]
    New {
        /// Environment name. Defaults to the requested morloc version
        /// (`v0.90.0`), or `latest` when tracking the latest release.
        name: Option<String>,
        /// Language toolchain(s) to KEEP installed regardless of use: `lang` or
        /// `lang@version` (e.g. --lang py@3.12 --lang r). Repeatable or
        /// comma-separated. Optional -- any language a built module uses is
        /// provisioned automatically on demand; pin one here only to keep it
        /// installed even when no module needs it (a general toolchain).
        #[arg(long)]
        lang: Vec<String>,
        /// morloc version to provision (e.g. 0.98.0). Omit for the latest release.
        #[arg(long = "morloc-version")]
        morloc_version: Option<String>,
        /// Backend/engine: podman, docker, apptainer, singularity, or none (native).
        #[arg(long, value_enum)]
        engine: Option<EngineArg>,
        /// Create a DEV environment from a morloc source tree at this path:
        /// provision the tooling (a container image with a baked ghcup/stack/cargo
        /// toolchain, plus the pixi env) from the source's build files (no release
        /// download). The source is not mounted: build the compiler + runtime by
        /// running `mim shell` from inside the source tree.
        /// `--morloc-version` then sets the stdlib base only. Docker/podman + local
        /// scope only.
        #[arg(long, help_heading = "Advanced")]
        dev: Option<String>,
        /// Adopt a locally-built morloc runtime instead of a release. DIR must
        /// contain a `morloc` binary and a `runtime/` workspace source.
        #[arg(long = "local-runtime", value_name = "DIR", help_heading = "Advanced",
              conflicts_with_all = ["morloc_version", "dev"])]
        local_runtime: Option<String>,
        /// A file of apt packages to bake into the image, one per line.
        /// Container backend only.
        #[arg(long = "system-packages-file")]
        system_packages_file: Option<String>,
        /// A file of conda match-specs added to the pixi solve, one per line.
        #[arg(long = "conda-packages-file")]
        conda_packages_file: Option<String>,
        /// A morloc-module pin file (`name hash` per line) deposited into the
        /// environment. The compiler resolves imports against it on demand;
        /// modules are NOT installed here. Repeatable.
        #[arg(long = "modules-file")]
        modules_file: Vec<String>,
        /// Do not fetch/deposit the default stdlib snapshot for this environment.
        /// Use with `--modules-file` to supply your own base library instead.
        #[arg(long = "no-default-modules")]
        no_default_modules: bool,
        /// Directory of dotfiles to copy into the environment's home
        /// (.bashrc, .vimrc, .config/...). Docker/podman only.
        #[arg(long)]
        dotfiles: Option<String>,
        /// Host directory to bind-mount as the environment's $HOME, created if
        /// absent. Its contents live on the host, so they survive `mim rm` and
        /// are shared with it in both directions. Every program run in the
        /// environment gets full read/write access to that directory.
        /// Docker/podman only; not combinable with --dotfiles.
        #[arg(long = "mount-home", conflicts_with = "dotfiles")]
        mount_home: Option<String>,
        /// Shared memory (/dev/shm) given to the container, e.g. 2g, 512m
        /// (default 2g). Morloc passes large values between languages through
        /// shared memory, so size it for the biggest data a program handles.
        /// Docker/podman only; apptainer and the native backend use the host's.
        #[arg(long = "shm-size", value_name = "SIZE")]
        shm_size: Option<String>,
        /// Path to a corporate CA bundle (PEM/DER) to trust for this
        /// environment's package fetches, for use behind a TLS-inspection
        /// firewall. The certificates are validated and normalized; the file is
        /// pointed at by SSL_CERT_FILE for host solves and baked into container
        /// images.
        #[arg(long = "cert-bundle")]
        cert_bundle: Option<String>,
        /// Container base image: `heavy` (ubuntu:24.04, default) or `light`
        /// (debian:bookworm-slim). Container backends only.
        #[arg(long, value_enum)]
        base: Option<BaseImage>,
        /// CPU architecture to build the container image for (default: this
        /// machine's). `amd64` and `aarch64` are accepted spellings. A foreign
        /// architecture builds and runs under the engine's emulation (Rosetta
        /// or QEMU), which is slow but produces an image that deploys natively
        /// on that architecture. Docker/podman only.
        #[arg(long, value_enum)]
        arch: Option<arch::Arch>,
        /// Create in system scope (requires root)
        #[arg(long)]
        system: bool,
        /// Tag the new environment as the default (used when a command is given
        /// no explicit --env), replacing any current default.
        #[arg(long = "set-default")]
        set_default: bool,
        /// Skip provisioning + morloc init after creation
        #[arg(long)]
        no_init: bool,
        /// Choose every setting through interactive prompts instead of taking
        /// the defaults. Requires a terminal.
        #[arg(long, conflicts_with_all = ["non_interactive", "local_runtime"])]
        wizard: bool,
        /// Install this file as the environment's env.flags.yaml: the engine
        /// flags for its `build`, `run` and `start` phases, per engine. The file
        /// is validated and copied whole. Container backends only.
        #[arg(long, value_name = "FILE")]
        flagfile: Option<String>,
        /// One-shot engine flag for the image build, appended to
        /// env.flags.yaml `build.<engine>` for this invocation only (repeatable;
        /// not persisted). Container backends only.
        #[arg(short = 'x', long = "engine-arg", allow_hyphen_values = true, value_parser = engine_arg_value)]
        engine_arg: Vec<String>,
        /// Accepted for compatibility and ignored: this is the default.
        #[arg(long, hide = true)]
        non_interactive: bool,
    },
    /// Run a command in an environment
    #[command(display_order = 2)]
    #[command(after_help = "\
Examples:
  # runs in default env (see `mim ls`)
  mim run -- morloc --version
  # run in specific env
  mim run --env dev -- morloc make svc.loc
  # one-shot engine flags: appended (-x) or a replacement file (--flagfile)
  mim run -x --device=/dev/dri -- ./prog render
  mim run --flagfile gpu.yaml -- ./prog render")]
    Run {
        /// Command to run inside the container
        command: Vec<String>,
        /// Environment to run in (default: the default environment)
        #[arg(long)]
        env: Option<String>,
        /// Pass environment variable to the container (KEY=VALUE)
        #[arg(long = "env-var")]
        env_vars: Vec<String>,
        /// Read environment variables from a file (one KEY=VALUE per line)
        #[arg(long)]
        env_file: Option<String>,
        /// One-shot engine flag, appended to env.flags.yaml `run.<engine>`
        /// for this invocation only (repeatable; not persisted)
        #[arg(short = 'x', long = "engine-arg", allow_hyphen_values = true, value_parser = engine_arg_value)]
        engine_arg: Vec<String>,
        /// Use this flag file instead of the environment's env.flags.yaml for
        /// this invocation only (the persisted file is not changed). Same
        /// schema; -x flags are appended after it.
        #[arg(long, value_name = "FILE")]
        flagfile: Option<String>,
        /// Expose a SLURM submission bridge inside the container so
        /// labeled remote calls (`big:fn x`) can submit jobs to the
        /// host's sbatch. Requires the environment to use the
        /// Apptainer engine. Each remote job is launched on its
        /// compute node via `mim run --env <name> --
        /// <nexus> --call-packet ...`, so the same env (same .sif,
        /// same MORLOC_HOME) is used on driver and worker; the
        /// mim binary must be reachable at the same path
        /// on every compute node (typical: `~/.local/bin` on
        /// NFS-shared $HOME).
        #[arg(long)]
        slurm_bridge: bool,
    },
    /// Open an interactive shell in an environment
    #[command(display_order = 2)]
    #[command(after_help = "\
Examples:
  mim shell
  mim shell --env dev

Without --env, the default environment is used.")]
    Shell {
        /// Environment to open a shell in (default: the default environment)
        #[arg(long)]
        env: Option<String>,
        /// Pass environment variable to the container (KEY=VALUE)
        #[arg(long = "env-var")]
        env_vars: Vec<String>,
        /// Read environment variables from a file (one KEY=VALUE per line)
        #[arg(long)]
        env_file: Option<String>,
        /// One-shot engine flag, appended to env.flags.yaml `run.<engine>`
        /// for this invocation only (repeatable; not persisted)
        #[arg(short = 'x', long = "engine-arg", allow_hyphen_values = true, value_parser = engine_arg_value)]
        engine_arg: Vec<String>,
        /// Use this flag file instead of the environment's env.flags.yaml for
        /// this invocation only (the persisted file is not changed). Same
        /// schema; -x flags are appended after it.
        #[arg(long, value_name = "FILE")]
        flagfile: Option<String>,
    },
    /// Remove a morloc environment
    #[command(display_order = 3)]
    #[command(after_help = "\
Examples:
  mim rm myenv
  sudo mim rm myenv --system")]
    Rm {
        /// Environment name(s) to remove
        names: Vec<String>,
        /// Remove from system scope (requires root)
        #[arg(long)]
        system: bool,
    },
    /// Remove all morloc environments
    #[command(display_order = 8)]
    #[command(after_help = "\
Examples:
  mim nuke
  mim nuke --yes
  mim nuke --images
  sudo mim nuke --system
  sudo mim nuke --system --images --yes")]
    Nuke {
        /// Remove system-scope environments instead of local (requires root)
        #[arg(long)]
        system: bool,
        /// Also remove the base container images the removed environments were
        /// built from, except those a remaining environment still uses
        #[arg(long)]
        images: bool,
        /// Skip confirmation prompt
        #[arg(long)]
        yes: bool,
    },
    /// List morloc environments
    #[command(display_order = 4)]
    #[command(after_help = "\
Examples:
  mim ls
  mim ls --system")]
    Ls {
        /// Show only system environments
        #[arg(long)]
        system: bool,
        /// Show only local environments
        #[arg(long)]
        local: bool,
    },
    /// Show configuration and installed environments
    #[command(display_order = 5)]
    #[command(after_help = "\
Examples:
  mim info
  mim info myenv")]
    Info {
        /// Environment name (show details for this environment)
        name: Option<String>,
        /// Look up the system-scope environment (when name is shadowed locally)
        #[arg(long)]
        system: bool,
        /// List every package in the solved world (from pixi.lock) at its
        /// locked version, instead of the summary
        #[arg(long)]
        packages: bool,
    },
    /// Check environment health and diagnose issues
    #[command(display_order = 6)]
    #[command(after_help = "\
Examples:
  mim doctor
  mim doctor --env myenv
  mim doctor --deep")]
    Doctor {
        /// Environment to check (default: the default environment)
        #[arg(long)]
        env: Option<String>,
        /// Look up --env in the system scope
        #[arg(long, requires = "env")]
        system: bool,
        /// Run checks inside the container (slower, more thorough)
        #[arg(long)]
        deep: bool,
        /// Treat warnings as errors (non-zero exit on warnings)
        #[arg(long)]
        strict: bool,
        /// Additionally check SLURM-bridge prerequisites (sbatch on
        /// PATH, build.yaml has slurm-support, env image resolvable,
        /// mim binary path mirrorable, runtime dir
        /// writable). Run this before relying on `--slurm-bridge` on
        /// a new cluster.
        #[arg(long)]
        slurm: bool,
    },
    /// Rebuild an environment (optionally moving its morloc version)
    #[command(display_order = 7)]
    #[command(after_help = "\
Examples:
  mim update                        # re-solve/rebuild at the current version
  mim update --env myenv
  mim update --env myenv --reinit           # discard the solve and rebuild from scratch
  mim update --env myenv --latest           # move to the newest release
  mim update --env myenv --morloc-version 0.98.0   # move to a specific version
  mim update --env myenv -x --no-cache      # rebuild with an engine build flag

Persistent build flags belong in the env's env.flags.yaml `build:` section.
Without --latest/--morloc-version, the environment keeps its current morloc
version; changing settings (packages, dotfiles, default) is `mim modify`.")]
    Update {
        /// Environment to update (default: the default environment)
        #[arg(long)]
        env: Option<String>,
        /// Move this environment to a specific morloc version, then re-solve and
        /// rebuild. Omit to keep the environment's current morloc version.
        #[arg(long = "morloc-version", conflicts_with = "latest")]
        morloc_version: Option<String>,
        /// Move this environment to the newest morloc release, then re-solve and
        /// rebuild.
        #[arg(long)]
        latest: bool,
        /// Discard what was built and rebuild from the environment's settings and
        /// installed programs: the solved toolchain, its lock, the scratch builds
        /// and the language bindings all go, then everything is solved and built
        /// again. Repairs a stale or half-built environment.
        #[arg(long)]
        reinit: bool,
        /// Proceed even if an installed module declares a morloc-version range
        /// that excludes the target compiler. Without this, such a conflict
        /// aborts the update (leaving the environment untouched).
        #[arg(long)]
        ignore_module_compat: bool,
        /// One-shot engine flag for this rebuild's image build, appended to
        /// env.flags.yaml `build.<engine>` (repeatable; not persisted). Forces
        /// the rebuild even when the requirements are unchanged. Container
        /// backends only.
        #[arg(short = 'x', long = "engine-arg", allow_hyphen_values = true, value_parser = engine_arg_value)]
        engine_arg: Vec<String>,
    },
    /// Change an environment's settings (without moving its morloc version)
    #[command(display_order = 8)]
    #[command(after_help = "\
Examples:
  mim modify --env myenv --set-default   # make myenv your default
  sudo mim modify --env shared --set-default --system
  mim modify --env myenv --env-name newname   # rename it (a default follows)
  mim modify --env myenv --dotfiles ~/mydots
  mim modify --env myenv --mount-home ~/morloc-homes/myenv
  mim modify --env myenv --conda-packages-file tools.conda
  mim modify --env myenv --system-packages-file tools.apt
  mim modify --env myenv --lang py@3.13
  mim modify --env myenv --flagfile flags.yaml  # engine flags per phase

Every setting that can be added can also be taken away. `--no-<flag>` clears
what the corresponding flag set:
  mim modify --env myenv --no-lang              # unpin every language
  mim modify --env myenv --no-conda-packages-file   # drop the conda extras
  mim modify --env myenv --no-cert-bundle       # stop trusting the corporate CA
  mim modify --env myenv --no-mount-home        # back to the env-owned home
  mim modify --env myenv --no-dotfiles          # take the copied dotfiles back
  mim modify --env myenv --no-flagfile          # drop the engine flags
  mim modify --env myenv --no-modules-file extra.txt   # drop one pin file
  mim modify --env myenv --unset-default        # stop being the default")]
    Modify {
        /// Environment to modify (default: the default environment)
        #[arg(long)]
        env: Option<String>,
        /// Rename the environment. Its directories move, its built image is
        /// re-tagged and its solved conda prefix is copied to the volume for
        /// the new name; a default that named it follows. Refused while the
        /// environment is being served. Container backends only: a native
        /// environment's toolchain and programs are built at paths that
        /// include its name. No rebuild. The reversal is renaming it back.
        #[arg(long = "env-name", value_name = "NAME")]
        env_name: Option<String>,
        /// Re-pin language toolchain(s): `lang` or `lang@version` (repeatable /
        /// comma-separated). Triggers a rebuild at the current morloc version.
        #[arg(long)]
        lang: Vec<String>,
        /// Drop every pinned language, leaving the environment with no baseline
        /// toolchain (languages are then provisioned on demand at `morloc make`).
        /// Triggers a rebuild.
        #[arg(long = "no-lang", conflicts_with = "lang")]
        no_lang: bool,
        /// Replace the env's apt package list with the contents of this file, one
        /// package per line (`#` comments and blank lines ignored). Container
        /// backend only. Triggers a rebuild. To change packages, edit the file
        /// and re-apply.
        #[arg(long = "system-packages-file")]
        system_packages_file: Option<String>,
        /// Empty the env's apt package list. Container backend only. Triggers a
        /// rebuild.
        #[arg(long = "no-system-packages-file", conflicts_with = "system_packages_file")]
        no_system_packages_file: bool,
        /// Replace the env's conda package list with the contents of this file,
        /// one match-spec per line (`#` comments and blank lines ignored), e.g.
        /// `jq` or `hyperfine>=1.18`. Any backend. Triggers a rebuild.
        #[arg(long = "conda-packages-file")]
        conda_packages_file: Option<String>,
        /// Empty the env's conda package list, re-solving the world without the
        /// extras. Any backend. Triggers a rebuild.
        #[arg(long = "no-conda-packages-file", conflicts_with = "conda_packages_file")]
        no_conda_packages_file: bool,
        /// Deposit a morloc-module pin file (`name hash` per line) into the
        /// environment. The compiler resolves imports against it on demand; no
        /// rebuild, no install. Repeatable.
        #[arg(long = "modules-file")]
        modules_file: Vec<String>,
        /// Remove a deposited module-pin file by name (as shown by `mim info`),
        /// e.g. `stdlib.txt`. Repeatable. Modules pinned only by that file fall
        /// back to resolving at latest. No rebuild.
        #[arg(long = "no-modules-file", value_name = "NAME")]
        no_modules_file: Vec<String>,
        /// Directory of dotfiles to copy into the environment's home
        /// (.bashrc, .vimrc, .config/...). Overwrites like `cp -rf`, and
        /// replaces any previous set; docker/podman only. No rebuild.
        #[arg(long)]
        dotfiles: Option<String>,
        /// Take back the copied dotfiles: remove the files still identical to
        /// what was copied in, and keep (reporting) any edited since.
        /// Docker/podman only. No rebuild.
        #[arg(long = "no-dotfiles", conflicts_with = "dotfiles")]
        no_dotfiles: bool,
        /// Host directory to bind-mount as the environment's $HOME (created if
        /// absent). The host directory itself is never copied, moved or deleted.
        /// Use --no-mount-home to go back to the env-owned home. Docker/podman
        /// only. No rebuild.
        #[arg(long = "mount-home", conflicts_with = "dotfiles")]
        mount_home: Option<String>,
        /// Stop bind-mounting a host home; the environment goes back to its own
        /// home. The host directory is left exactly as it is. Docker/podman only.
        /// No rebuild.
        #[arg(long = "no-mount-home", conflicts_with = "mount_home")]
        no_mount_home: bool,
        /// Set the shared memory (/dev/shm) given to the container, e.g. 4g,
        /// 512m. Applies from the next run; docker/podman only. No rebuild.
        #[arg(long = "shm-size", value_name = "SIZE")]
        shm_size: Option<String>,
        /// Reset the container's shared memory to the default (2g).
        /// Docker/podman only. No rebuild.
        #[arg(long = "no-shm-size", conflicts_with = "shm_size")]
        no_shm_size: bool,
        /// Replace the environment's env.flags.yaml with this file: the engine
        /// flags for its `build`, `run` and `start` phases, per engine. The file
        /// is validated and copied whole; it is everything, not an addition.
        /// `run`/`start` flags apply from the next launch; `build` flags at the
        /// next `update`. Container backends only. No rebuild.
        #[arg(long, value_name = "FILE")]
        flagfile: Option<String>,
        /// Remove the environment's env.flags.yaml, leaving no extra engine
        /// flags for any phase. Container backends only. No rebuild.
        #[arg(long = "no-flagfile", conflicts_with = "flagfile")]
        no_flagfile: bool,
        /// Replace the corporate CA bundle trusted by this environment (host
        /// path to a PEM/DER file). Re-validates the certificates and triggers a
        /// rebuild so the new CA is applied. Use after the corporate CA rotates.
        #[arg(long = "cert-bundle")]
        cert_bundle: Option<String>,
        /// Stop trusting a corporate CA: drop the environment's copies of the
        /// bundle and rebuild without them. The source bundle on your system is
        /// never touched. Triggers a rebuild.
        #[arg(long = "no-cert-bundle", conflicts_with = "cert_bundle")]
        no_cert_bundle: bool,
        /// Switch the container base image (`heavy` = ubuntu:24.04, `light` =
        /// debian:bookworm-slim) and rebuild. Container backends only.
        #[arg(long, value_enum)]
        base: Option<BaseImage>,
        /// Tag this environment as the default (used when a command is given no
        /// explicit --env). Writes your personal (local) default, even for a
        /// system-scope env; add --system to set the machine-wide default. No rebuild.
        #[arg(long = "set-default")]
        set_default: bool,
        /// Stop this environment being the default, leaving no personal default
        /// set (add --system to clear the machine-wide one). Commands then need an
        /// explicit --env. No rebuild.
        #[arg(long = "unset-default", conflicts_with = "set_default")]
        unset_default: bool,
        /// With --set-default / --unset-default, write the machine-wide (system)
        /// default instead of your personal one (requires root).
        #[arg(long)]
        system: bool,
    },

    // -- Deployment --
    /// Serve an environment over the network
    #[command(display_order = 20)]
    #[command(after_help = "\
Examples:
  mim start                       # serve the default environment's exposed set
  mim start --env myenv -p 9090
  mim start --mcp mymodule -p 9000   # serve one module as MCP/HTTP
  mim start --flagfile alt.yaml -p 9090   # a second instance under other flags")]
    Start {
        /// Environment to serve (default: the default environment)
        #[arg(long)]
        env: Option<String>,
        /// Ad-hoc: serve just this one installed module over MCP, ignoring the
        /// exposed set. Default (no --mcp) serves the environment's exposed
        /// views (managed with `mim view`).
        #[arg(long, value_name = "PROGRAM")]
        mcp: Option<String>,
        /// Bearer token required on HTTP requests. Falls back to the
        /// MORLOC_MCP_TOKEN environment variable.
        #[arg(long = "auth-token", value_name = "TOKEN")]
        auth_token: Option<String>,
        /// Expose the MCP server off-loopback (publish on 0.0.0.0 instead of
        /// the default 127.0.0.1). Requires a token and --allow-plaintext.
        #[arg(long)]
        expose: bool,
        /// Acknowledge that an exposed (--expose) MCP endpoint sends its bearer
        /// token and traffic in cleartext (no TLS). Required to expose off-box.
        #[arg(long = "allow-plaintext")]
        allow_plaintext: bool,
        /// Permit an exposed MCP endpoint with no token (an open, unauthenticated
        /// server on the network). Strongly discouraged.
        #[arg(long = "allow-no-auth")]
        allow_no_auth: bool,
        /// DANGEROUS. Serve the loopback MCP endpoint unauthenticated even where
        /// it cannot be confined to the host's loopback (Docker Desktop / podman
        /// machine), leaving it reachable by any container co-resident on the
        /// engine's network. Only use on a host you fully trust.
        #[arg(long = "unsafe")]
        unsafe_serve: bool,
        /// Serve eval without a bearer token even off-box. Eval asks for one
        /// because it runs expressions the caller writes rather than the
        /// functions you exported, and a single call can rebuild a pool. It is
        /// already waived for a host-confined endpoint.
        #[arg(long)]
        eval_allow_no_auth: bool,
        /// Port to serve on (default: 9000 when serving MCP or eval, else 8080,
        /// or the next free port above it). HOST:CONTAINER maps the two where
        /// the engine publishes ports, which an exposed container serve does;
        /// a host-network, Apptainer or native serve has no mapping.
        #[arg(short, long, value_parser = parse_port)]
        port: Option<(u16, u16)>,
        /// Pass environment variable to the container (KEY=VALUE)
        #[arg(long = "env-var")]
        env_vars: Vec<String>,
        /// Read environment variables from a file (one KEY=VALUE per line)
        #[arg(long)]
        env_file: Option<String>,
        /// One-shot engine flag, appended to env.flags.yaml `start.<engine>`
        /// for this invocation only (repeatable; not persisted)
        #[arg(short = 'x', long = "engine-arg", allow_hyphen_values = true, value_parser = engine_arg_value)]
        engine_arg: Vec<String>,
        /// Use this flag file instead of the environment's env.flags.yaml for
        /// this invocation only (the persisted file is not changed). Same
        /// schema; -x flags are appended after it.
        #[arg(long, value_name = "FILE")]
        flagfile: Option<String>,
        /// Replace an already-running server
        #[arg(long)]
        force: bool,
        /// Host name or address clients use to reach this serve, put in the
        /// printed URLs and MCP client config (default: 127.0.0.1, which only
        /// a client on this machine can use)
        #[arg(long, value_name = "HOST")]
        advertise_host: Option<String>,
    },
    /// Stop a running server
    #[command(display_order = 21)]
    #[command(after_help = "\
Examples:
  mim stop              # stop the default environment
  mim stop --env myenv
  mim stop --forget     # drop a record mim cannot verify")]
    Stop {
        /// Environment to stop (default: the default environment)
        #[arg(long)]
        env: Option<String>,
        /// Drop the serve record without signalling anything
        #[arg(long)]
        forget: bool,
    },
    /// Stream logs from a running server
    #[command(display_order = 22)]
    #[command(after_help = "\
Examples:
  mim logs              # logs from the only running server
  mim logs --env myenv
  mim logs -f --env myenv     # follow mode")]
    Logs {
        /// Environment whose logs to stream (default: the default environment)
        #[arg(long)]
        env: Option<String>,
        /// Follow log output
        #[arg(short, long)]
        follow: bool,
    },
    /// Freeze the environment into a self-contained deployment image
    #[command(display_order = 23)]
    #[command(after_help = "\
Examples:
  mim freeze
  mim freeze --tag dna-service:v1
  mim freeze --tag dna-service:v1 --save ./dna-service-v1.tar

The image serves the exposed set and runs the same programs from a command
line. It is left in the engine's image store; move it with a registry push,
with --save, or by rebuilding it.

Before building, the installed programs are audited: a tool-state directory
(a cargo target/, .git/, ...) refuses the freeze, and an unusually large
program or an environment with no programs asks for confirmation. --force
answers all three.")]
    Freeze {
        /// Environment to freeze (default: the default environment)
        #[arg(long)]
        env: Option<String>,
        /// Image tag to build (default: morloc-<env>:<morloc version>)
        #[arg(short, long)]
        tag: Option<String>,
        /// Also write the image to a tarball, for a machine with no registry
        /// between it and this one. Load it there with `docker load -i <path>` (or `podman load`).
        #[arg(long)]
        save: Option<String>,
        /// Build a slim image: the programs and what runs them, without the
        /// compiler, the build toolchain, or pixi. It cannot eval or build.
        /// Default tag: morloc-<env>:<morloc version>-slim.
        #[arg(long)]
        slim: bool,
        /// Freeze even when an installed program carries tool-state
        /// directories (a cargo target/, a .git/, ...) or is unusually large.
        /// The fix those refusals ask for is the project's .morlocignore.
        #[arg(long)]
        force: bool,
    },
    /// Evaluate a morloc expression against a running server
    #[command(display_order = 25)]
    #[command(after_help = "\
Examples:
  mim eval 'add 1 2'
  mim eval --env myenv 'map (add 1) [1,2,3]'
  mim eval -p 9090 'greet \"world\"'")]
    Eval {
        /// Expression to evaluate
        #[arg(allow_hyphen_values = true)]
        expr: String,
        /// Environment whose serve to evaluate against
        /// (default: the default environment)
        #[arg(long)]
        env: Option<String>,
        /// Port of the serve (default: the port the running serve reported)
        #[arg(short, long)]
        port: Option<u16>,
        /// Bearer token, when the serve requires one
        /// (default: $MORLOC_MCP_TOKEN)
        #[arg(long)]
        auth_token: Option<String>,
    },
    /// Build and install a module into an environment
    #[command(display_order = 4)]
    #[command(after_help = "\
Examples:
  mim install main.loc              # installs under the module name
  mim install --env dev ./mypkg     # installs a package directory into 'dev'

Before the build, mim reads the program's declared dependencies and solves
them into the environment. The build is then
  mim run -- morloc make --install <file>
  (or: mim run -- morloc install --build <dir> for a directory)")]
    Install {
        /// Morloc source file (.loc) or package directory to build and install.
        /// A directory is treated as a package (main.loc + package.yaml). The
        /// installed program is named after its module (the `module <name>`
        /// declaration), not the source file, so it is exposed/served by that
        /// module name.
        src: String,
        /// Environment to install into (default: the default environment)
        #[arg(long)]
        env: Option<String>,
        /// One-shot engine flag, appended to env.flags.yaml `run.<engine>`
        /// for this invocation only (repeatable; not persisted)
        #[arg(short = 'x', long = "engine-arg", allow_hyphen_values = true, value_parser = engine_arg_value)]
        engine_arg: Vec<String>,
        /// Use this flag file instead of the environment's env.flags.yaml for
        /// this invocation only (the persisted file is not changed). Same
        /// schema; -x flags are appended after it.
        #[arg(long, value_name = "FILE")]
        flagfile: Option<String>,
    },
    /// Fetch curated example programs (the morloc-dungeon) for a morloc version
    #[command(display_order = 10)]
    #[command(after_help = "\
Examples:
  mim demos                       # all demos for the active env's morloc (or latest)
  mim demos --list                # list without downloading
  mim demos --tag rust-examples   # only the rust-examples group
  mim demos --morloc-version 0.98.2

Demos are extracted into examples-<tag>-<version>/ in the current directory.")]
    Demos {
        /// List the demos and their tags without downloading anything
        #[arg(long)]
        list: bool,
        /// Only demos carrying this tag (a single tag)
        #[arg(long)]
        tag: Option<String>,
        /// morloc version to fetch demos for. Default: the active environment's
        /// version, or the latest morloc release when not in an environment.
        #[arg(long = "morloc-version")]
        morloc_version: Option<String>,
        /// Overwrite the output directory if it already exists
        #[arg(long)]
        force: bool,
    },
    /// Declare which installed modules are served, and how (edits state only;
    /// run `start` to realize it). Covers the network views (MCP, API) and the
    /// eval capability; the CLI view is local (`mim run`).
    #[command(display_order = 23)]
    #[command(after_help = "\
Examples:
  mim view                          # show this environment's views
  mim view add dna --as mcp
  mim view add util --as mcp,api
  mim view eval --allow dna,stats
  mim view rm dna

A view is what an adapter shows of an environment: the MCP view and the API
view are independent sets. Installing a module makes it importable; adding it
to a view makes it callable over the network. `mim start` serves the views.")]
    View {
        #[command(subcommand)]
        action: Option<ViewAction>,
        /// Environment to show (default: the default environment). Only used
        /// when no subcommand is given.
        #[arg(long)]
        env: Option<String>,
    },
    /// Report environment paths for build tooling (no building is done)
    #[command(display_order = 9)]
    #[command(after_help = "\
Examples:
  mim env prefix
  make install --prefix=$(mim env prefix)
  R CMD INSTALL --library=$(mim env prefix --lang r) mypkg")]
    Env {
        #[command(subcommand)]
        action: EnvAction,
    },
    /// Remove build caches and temporary files from an environment
    #[command(display_order = 9)]
    #[command(after_help = "\
Examples:
  mim clean                  # pool build outputs and stale temporary files
  mim clean myenv --crates   # also the compiled crate cache
  mim clean --uninstalled    # also forget programs built but never installed
  mim clean --dry-run

Inside an environment, cleans that environment.")]
    Clean {
        /// Environment name (default: the default environment)
        name: Option<String>,
        /// Look up the system-scope environment (when name is shadowed locally)
        #[arg(long)]
        system: bool,
        /// Also remove the compiled crate cache; the next Rust build recompiles it
        #[arg(short = 'c', long)]
        crates: bool,
        /// Also drop the requirements of programs built but never installed,
        /// and re-solve the environment to its installed programs
        #[arg(short = 'u', long)]
        uninstalled: bool,
        /// Print what would be removed, and remove nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// List running servers
    #[command(display_order = 27)]
    #[command(after_help = "\
Examples:
  mim status")]
    Status,

    // -- In-environment dependency agent (hidden) --
    //
    // These run INSIDE a managed environment, not on the host. The morloc
    // compiler invokes `mim sync ...` as its build hook (MORLOC_BUILD_HOOK points
    // at this binary); `spec` is for a user in an entered shell. Hidden
    // because they are an internal contract with the compiler, not part of the
    // manager's user-facing surface. See `envagent`.
    #[command(hide = true)]
    Sync {
        /// The key under which the spec is stored
        #[arg(long)]
        name: String,
        /// Path to the program's `envspec.json`
        #[arg(long)]
        spec: std::path::PathBuf,
        /// Project root (the entry module's directory) against which local
        /// (filesystem-path) dependency paths are resolved.
        #[arg(long)]
        root: Option<std::path::PathBuf>,
        /// Record as an installed program, not a transient local build
        #[arg(long)]
        installed: bool,
    },
    /// Print the merged pixi manifest for the current declared world
    #[command(hide = true)]
    Spec,
}

#[derive(Debug, Subcommand)]
enum EnvAction {
    /// Print the install prefix where this environment expects native
    /// dependencies. `mim` does no building; this only reports the location the
    /// pools search. Default (no --lang) is the C++/general prefix, which holds
    /// include/ and lib/ subdirs.
    Prefix {
        /// Environment name (default: the default environment)
        #[arg(long)]
        env: Option<String>,
        /// Language-specific target: cpp (default; the prefix root), r
        /// (modules/R, for R CMD INSTALL --library), py (modules/python)
        #[arg(long)]
        lang: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ViewAction {
    /// Add a module to one or more views
    Add {
        /// Installed module name
        module: String,
        /// Adapters to appear in (comma-separated: mcp, api)
        #[arg(long = "as", value_enum, value_delimiter = ',', required = true)]
        protocols: Vec<Protocol>,
        /// Environment (default: the default environment)
        #[arg(long)]
        env: Option<String>,
    },
    /// Remove a module from every view
    Rm {
        /// Module name
        module: String,
        /// Environment (default: the default environment)
        #[arg(long)]
        env: Option<String>,
    },
    /// Show this environment's views
    List {
        /// Environment (default: the default environment)
        #[arg(long)]
        env: Option<String>,
    },
    /// Enable (or update) the eval capability with a sandbox allow-list
    Eval {
        /// Modules eval may import (comma-separated). Independent of the views:
        /// eval composes generic code a fixed set of tools cannot express, and
        /// may need a module that is not itself callable. Omit for an empty
        /// allow-list; use --off to disable eval.
        #[arg(long, value_delimiter = ',')]
        allow: Vec<String>,
        /// Disable the eval capability
        #[arg(long, conflicts_with = "allow")]
        off: bool,
        /// Environment (default: the default environment)
        #[arg(long)]
        env: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, ValueEnum)]
enum EngineArg {
    Docker,
    Podman,
    Apptainer,
    /// Alias for Apptainer (the older binary name). Both resolve to
    /// ContainerEngine::Apptainer; the runtime executable is detected later.
    Singularity,
    /// The native (no-container) backend: provision a host toolchain via pixi.
    None,
}

/// A tested container base image. Both are Debian-family (apt / `/etc/ssl` /
/// `update-ca-certificates`), so the generated Dockerfile is identical; they
/// differ in size, preinstalled packages, and which apt mirror they use --
/// which matters behind a firewall that allows one mirror host but not another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Default)]
enum BaseImage {
    /// ubuntu:24.04 -- more preinstalled, broad mirror/CA compatibility (default).
    #[default]
    Heavy,
    /// debian:bookworm-slim -- minimal and smaller.
    Light,
}

impl BaseImage {
    fn image(self) -> &'static str {
        match self {
            BaseImage::Heavy => "docker.io/library/ubuntu:24.04",
            BaseImage::Light => CONTAINER_BASE_IMAGE,
        }
    }
}

impl From<EngineArg> for ContainerEngine {
    fn from(e: EngineArg) -> Self {
        match e {
            EngineArg::Docker => ContainerEngine::Docker,
            EngineArg::Podman => ContainerEngine::Podman,
            EngineArg::Apptainer | EngineArg::Singularity => ContainerEngine::Apptainer,
            // Native is always dispatched to its own flow before any command
            // converts an engine selection to a container engine.
            EngineArg::None => {
                unreachable!("EngineArg::None (native) must be handled before this conversion")
            }
        }
    }
}

/// A `-p` value: `PORT`, or `HOST:CONTAINER` where the serve maps ports.
fn parse_port(s: &str) -> std::result::Result<(u16, u16), String> {
    let parts: Vec<&str> = s.splitn(2, ':').collect();
    if parts.len() == 1 {
        let port: u16 = s.parse().map_err(|_| format!("Invalid port: {s}"))?;
        return Ok((port, port));
    }
    let host: u16 = parts[0]
        .parse()
        .map_err(|_| format!("Invalid host port: {}", parts[0]))?;
    let container: u16 = parts[1]
        .parse()
        .map_err(|_| format!("Invalid container port: {}", parts[1]))?;
    Ok((host, container))
}

// ======================================================================
// Main
// ======================================================================

pub(crate) fn main() -> ExitCode {
    #[cfg(unix)]
    {
        use nix::sys::signal::{signal, SigHandler, Signal};
        unsafe { let _ = signal(Signal::SIGPIPE, SigHandler::SigDfl); }
    }

    let matches = match Cli::command()
        .help_template(build_help_template())
        .try_get_matches()
    {
        Ok(m) => m,
        Err(e) => {
            if e.kind() == clap::error::ErrorKind::UnknownArgument {
                let args: Vec<String> = std::env::args().collect();
                if let Some(fixed) = run_separator_hint(&args) {
                    eprintln!("Error: unrecognized arguments for 'run'.");
                    eprintln!();
                    eprintln!("Use -- to separate mim flags from the container command:");
                    eprintln!("  {fixed}");
                    return ExitCode::from(2);
                }
            }
            e.exit();
        }
    };
    let cli = Cli::from_arg_matches(&matches).unwrap();
    if cli.version {
        println!("mim {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let Some(cmd) = cli.command else {
        Cli::command()
            .help_template(build_help_template())
            .print_help()
            .ok();
        return ExitCode::from(2);
    };
    if cli.json && !emits_json(&cmd) {
        let msg = format!(
            "--json is not supported by `mim {}`: it has no JSON output",
            subcommand_name(&cmd)
        );
        println!("{}", serde_json::json!({ "error": msg }));
        return ExitCode::from(2);
    }
    match dispatch(cli.verbose, cli.json, cmd) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if let Some(text) = error_text(&err, cli.json) {
                if cli.json {
                    println!("{text}");
                } else {
                    eprintln!("{text}");
                }
            }
            ExitCode::from(exit_status(&err))
        }
    }
}

/// The command line a `mim run` with no `--` meant, when its command has
/// options of its own: mim's options as given, then `--`, then the command.
/// `None` when the arguments are not a run, or the unknown option comes before
/// the command (a mistyped mim option, not a missing separator). Which options
/// `run` takes, and which take a value, is read from its definition.
fn run_separator_hint(args: &[String]) -> Option<String> {
    let root = Cli::command();
    let sub = args.iter().skip(1).position(|a| !a.starts_with('-'))? + 1;
    if args[sub] != "run" {
        return None;
    }
    let run = root.find_subcommand("run")?;
    let option = |pred: &dyn Fn(&clap::Arg) -> bool| run.get_arguments().chain(root.get_arguments()).find(|a| pred(a));
    let takes_value = |token: &str| -> Option<bool> {
        if let Some(long) = token.strip_prefix("--") {
            let (name, inline) = long.split_once('=').map_or((long, false), |(n, _)| (n, true));
            let arg = option(&|a| a.get_long() == Some(name))?;
            Some(!inline && arg.get_action().takes_values())
        } else {
            let mut chars = token.strip_prefix('-')?.chars();
            let short = chars.next()?;
            let arg = option(&|a| a.get_short() == Some(short))?;
            Some(chars.as_str().is_empty() && arg.get_action().takes_values())
        }
    };
    let mut i = sub + 1;
    while i < args.len() && args[i].starts_with('-') {
        if args[i] == "--" {
            return None;
        }
        i += match takes_value(&args[i]) {
            Some(true) => 2,
            Some(false) => 1,
            None => return None,
        };
    }
    if i >= args.len() {
        return None;
    }
    let mut line = vec!["mim".to_string()];
    line.extend(args[1..=sub].iter().cloned());
    line.extend(args[sub + 1..i].iter().cloned());
    line.push("--".to_string());
    line.extend(args[i..].iter().cloned());
    Some(line.join(" "))
}

/// What `main` prints for an error, if anything: a failed doctor has printed
/// its report and a failed command its own output, which say what failed.
fn error_text(err: &ManagerError, json: bool) -> Option<String> {
    match err {
        ManagerError::DoctorFailed | ManagerError::ChildExited(_) => None,
        _ if json => Some(serde_json::json!({"error": format!("{err}")}).to_string()),
        _ => Some(err.to_string()),
    }
}

/// The process's exit status for an error: a failed command's or engine's
/// own, else 1. A status outside 1..=255 is 1, so a failure never exits 0.
fn exit_status(err: &ManagerError) -> u8 {
    let own = match err {
        ManagerError::ChildExited(code) | ManagerError::EngineError { code, .. } => *code,
        _ => 1,
    };
    u8::try_from(own).ok().filter(|c| *c != 0).unwrap_or(1)
}

/// Whether `cmd` writes JSON under `--json`. A command that does not is refused
/// rather than run, since output that ignores the flag is not what a caller
/// asking for JSON can use. Exhaustive, so a new command must decide.
fn emits_json(cmd: &Cmd) -> bool {
    match cmd {
        Cmd::Ls { .. } | Cmd::Info { .. } | Cmd::Doctor { .. } | Cmd::Status => true,
        Cmd::View { action: None, .. }
        | Cmd::View { action: Some(ViewAction::List { .. }), .. } => true,
        Cmd::View { .. } => false,
        Cmd::New { .. }
        | Cmd::Run { .. }
        | Cmd::Shell { .. }
        | Cmd::Rm { .. }
        | Cmd::Nuke { .. }
        | Cmd::Update { .. }
        | Cmd::Modify { .. }
        | Cmd::Start { .. }
        | Cmd::Stop { .. }
        | Cmd::Logs { .. }
        | Cmd::Freeze { .. }
        | Cmd::Eval { .. }
        | Cmd::Install { .. }
        | Cmd::Demos { .. }
        | Cmd::Env { .. }
        | Cmd::Sync { .. }
        | Cmd::Clean { .. }
        | Cmd::Spec => false,
    }
}

/// The name `cmd` was invoked by, for messages about it.
fn subcommand_name(cmd: &Cmd) -> &'static str {
    match cmd {
        Cmd::New { .. } => "new",
        Cmd::Run { .. } => "run",
        Cmd::Shell { .. } => "shell",
        Cmd::Rm { .. } => "rm",
        Cmd::Nuke { .. } => "nuke",
        Cmd::Ls { .. } => "ls",
        Cmd::Info { .. } => "info",
        Cmd::Doctor { .. } => "doctor",
        Cmd::Update { .. } => "update",
        Cmd::Modify { .. } => "modify",
        Cmd::Start { .. } => "start",
        Cmd::Stop { .. } => "stop",
        Cmd::Logs { .. } => "logs",
        Cmd::Freeze { .. } => "freeze",
        Cmd::Eval { .. } => "eval",
        Cmd::Install { .. } => "install",
        Cmd::Demos { .. } => "demos",
        Cmd::View { .. } => "view",
        Cmd::Env { .. } => "env",
        Cmd::Status => "status",
        Cmd::Sync { .. } => "sync",
        Cmd::Clean { .. } => "clean",
        Cmd::Spec => "spec",
    }
}

fn resolve_scope(system: bool) -> Scope {
    if system { Scope::System } else { Scope::Local }
}

// ======================================================================
// Dispatch
// ======================================================================

fn dispatch(verbose: bool, json: bool, cmd: Cmd) -> Result<()> {
    match cmd {
        // ---- new ----
        Cmd::New {
            name,
            lang,
            morloc_version,
            engine,
            dev,
            local_runtime,
            system_packages_file,
            conda_packages_file,
            modules_file,
            no_default_modules,
            dotfiles,
            mount_home,
            shm_size,
            cert_bundle,
            base,
            arch,
            system,
            set_default,
            no_init,
            wizard,
            flagfile,
            engine_arg,
            non_interactive: _,
        } => {
            if system { check_system_write_access()?; }
            // A named flag file is validated before anything is built or
            // written, so a schema error costs nothing.
            if let Some(f) = &flagfile {
                cfg::read_flag_file(std::path::Path::new(f))?;
            }
            // Validate the SHM size before anything is touched; the engine check
            // waits until the backend is known.
            let shm_size = shm_size
                .as_deref()
                .map(types::parse_shm_size)
                .transpose()
                .map_err(ManagerError::EnvError)?;
            // Resolve/validate the local runtime dir up front (clap already makes it
            // mutually exclusive with --morloc-version and --dev). An advanced,
            // flag-only mode: it is never offered interactively.
            let local_runtime = match local_runtime {
                Some(raw) => Some(resolve_local_runtime(&raw).map_err(ManagerError::EnvError)?),
                None => None,
            };
            // Read the package files up front so a bad path aborts before any
            // prompting or provisioning; every downstream path sees the list.
            let system_package =
                system_packages_file.as_deref().map(read_package_file).transpose()?.unwrap_or_default();
            let conda_package =
                conda_packages_file.as_deref().map(read_package_file).transpose()?.unwrap_or_default();
            // Module-pin snapshots are deposited (not solved); read them up front
            // too so a bad path aborts before provisioning. The default stdlib
            // snapshot (unless --no-default-modules) is fetched later, once the
            // concrete morloc version is known.
            let snapshots = SnapshotPlan {
                no_default: no_default_modules,
                user_files: read_snapshot_files(&modules_file)?,
            };
            // Prompting is opt-in. Creating an environment is the first thing a
            // new user does, and the defaults are the answer they almost always
            // want, so the bare command takes them rather than interrogating.
            if wizard && !io::stdin().is_terminal() {
                return Err(ManagerError::EnvError(
                    "--wizard needs a terminal to prompt on, and stdin is not one. \
                     Drop the flag to create the environment from defaults, or pass \
                     the settings as flags (see `mim new --help`)."
                        .to_string(),
                ));
            }

            // Prompt (in order) for dev source, version, backend, language pins,
            // system packages, scope, home, name, and default -- skipping any
            // dimension already fixed by a flag -- then dispatch.
            if wizard {
                let plan = match interactive_new_session(NewSessionInput {
                    name,
                    cli_version: morloc_version,
                    cli_engine: engine,
                    cli_lang: lang,
                    cli_system_package: system_package,
                    cli_conda_package: conda_package,
                    cli_system: system,
                    cli_dotfiles: dotfiles,
                    cli_mount_home: mount_home,
                    cli_set_default: set_default,
                    cli_dev: dev,
                    cli_cert_bundle: cert_bundle,
                })? {
                    Some(p) => p,
                    None => {
                        eprintln!("Cancelled.");
                        return Ok(());
                    }
                };
                if let Some(src) = plan.dev_source {
                    // A dev plan is always container + local (enforced in the session).
                    let Backend::Container(eng) = plan.backend else { unreachable!() };
                    return container_new_dev(
                        plan.scope, arch::ContainerTarget::new(eng, arch)?, Some(plan.name), src,
                        plan.lang, plan.system_packages, plan.conda_packages, plan.dotfiles,
                        plan.mount_home, shm_size, plan.cert_bundle,
                        base.unwrap_or_default().image().to_string(),
                        plan.requested_version, no_init, plan.make_default, &snapshots,
                        flagfile.as_deref(), &engine_arg,
                    );
                }
                return match plan.backend {
                    Backend::Native => {
                        refusal::check(
                            Substrate::Native,
                            &Requested {
                                system_packages: !plan.system_packages.is_empty(),
                                dotfiles: plan.dotfiles.is_some(),
                                mount_home: plan.mount_home.is_some(),
                                shm_size: shm_size.is_some(),
                                base: base.is_some(),
                                arch: arch.is_some(),
                                engine_args: !engine_arg.is_empty(),
                                flagfile: flagfile.is_some(),
                                slurm_bridge: false,
                                dev: false,
                                script_langs: &[],
                            },
                        )?;
                        native_new(
                            plan.scope, Some(plan.name), plan.lang, plan.conda_packages,
                            plan.requested_version, None, plan.cert_bundle, no_init, plan.make_default, verbose,
                            &snapshots,
                        )
                    }
                    Backend::Container(eng) => container_new_derived(
                        plan.scope, arch::ContainerTarget::new(eng, arch)?, Some(plan.name),
                        plan.lang, plan.system_packages, plan.conda_packages, plan.dotfiles,
                        plan.mount_home, shm_size, plan.cert_bundle,
                        base.unwrap_or_default().image().to_string(),
                        plan.requested_version, None, no_init, plan.make_default, &snapshots,
                        flagfile.as_deref(), &engine_arg,
                    ),
                };
            }

            // A local-runtime env has no release version to name itself after;
            // default its name to "local" rather than the misleading "latest".
            let name = name.or_else(|| local_runtime.as_ref().map(|_| "local".to_string()));

            let scope = resolve_scope(system);

            // A local-runtime env is supported at any scope, but a SYSTEM (shared)
            // env pinned to a developer-private runtime path is fragile: the path
            // must stay present and readable by whoever runs the env. Native system
            // envs additionally resolve the binary live on every `morloc make`;
            // container ones bake it at build time. Warn, do not block.
            if let Some(dir) = &local_runtime {
                if scope == Scope::System {
                    eprintln!(
                        "Warning: creating a SYSTEM-scope environment from a local runtime \
                         ({}). This shared environment depends on that path remaining present \
                         and readable; on the native backend it is resolved live on every \
                         build. Prefer a local-scope env for local-runtime testing.",
                        dir.display()
                    );
                }
            }

            // Backend fork: the native (no-container) backend has its own flow.
            // Choose it when explicitly requested (--engine none), when it is the
            // configured default, or -- with no explicit or configured choice --
            // when the host is native-capable (host-probed default).
            // A dev env is always a container in local scope; validate the flags
            // and force the container path (never native).
            if dev.is_some() {
                if matches!(engine, Some(EngineArg::None)) {
                    refuse(Substrate::Native, Setting::Dev)?;
                }
                if system {
                    return Err(dev_is_local_scope_only());
                }
            }
            let go_native = dev.is_none()
                && match &engine {
                    Some(EngineArg::None) => {
                        let profile = hostprobe::probe_host();
                        if !profile.native_capable {
                            return Err(ManagerError::EnvError(format!(
                                "the native backend is not available on this host: {}",
                                profile.reason
                            )));
                        }
                        true
                    }
                    Some(_) => false,
                    None => match cfg::read_active_config().map(|c| c.backend) {
                        Some(Backend::Container(_)) => false,
                        // A configured Native default (or no config) still requires
                        // the host to be native-capable NOW: a stale `native` config
                        // carried onto a host without native support (e.g. NixOS or a
                        // musl distro) must not silently create a native env; fall
                        // through to container.
                        _ => hostprobe::probe_host().native_capable,
                    },
                };
            if go_native {
                refusal::check(
                    Substrate::Native,
                    &Requested {
                        system_packages: !system_package.is_empty(),
                        dotfiles: dotfiles.is_some(),
                        mount_home: mount_home.is_some(),
                        shm_size: shm_size.is_some(),
                        base: base.is_some(),
                        arch: arch.is_some(),
                        engine_args: !engine_arg.is_empty(),
                        flagfile: flagfile.is_some(),
                        slurm_bridge: false,
                        dev: false,
                        script_langs: &[],
                    },
                )?;
                return native_new(scope, name, lang, conda_package, morloc_version, local_runtime, cert_bundle, no_init, set_default, verbose, &snapshots);
            }

            // Resolve engine: explicit flag > config default > auto-detect single > error
            // For --system, prefer system config so the env uses the system engine.
            let resolved_engine = if let Some(e) = engine {
                let eng: ContainerEngine = e.into();
                check_docker_socket(eng);
                eng
            } else if let Some(eng) = configured_container_engine(if system {
                // System scope: check system config first, then local
                cfg::read_config::<Config>(&cfg::config_path(Scope::System)).ok()
                    .or_else(|| cfg::read_active_config())
            } else {
                cfg::read_active_config()
            }) {
                eng
            } else {
                // No config -- try auto-detection over the shared engine catalog
                // (Apptainer/Singularity included so HPC-only hosts work out of
                // the box).
                let candidates: Vec<ContainerEngine> = ContainerEngine::ALL
                    .into_iter()
                    .filter(|e| container::engine_installed(*e))
                    .collect();
                match candidates.as_slice() {
                    [] => return Err(ManagerError::EngineNotFound),
                    [only] => {
                        if *only == ContainerEngine::Docker {
                            check_docker_socket(ContainerEngine::Docker);
                        }
                        *only
                    }
                    multi => {
                        let names: Vec<&str> = multi.iter().map(|e| e.name()).collect();
                        return Err(ManagerError::EnvError(format!(
                            "Multiple container engines are installed ({}) and no \
                             default is set.\nPass one with --engine, e.g.:\n  \
                             mim new <name> --engine {}\n\
                             The choice is remembered for later environments.",
                            names.join(", "),
                            multi[0].name(),
                        )));
                    }
                }
            };

            // What the request asks of the engine is checked before anything is
            // written; only script-provisioned languages wait for the runtime's
            // lang-support table (F139).
            refusal::check(
                Substrate::of_engine(resolved_engine),
                &Requested {
                    system_packages: !system_package.is_empty(),
                    dotfiles: dotfiles.is_some(),
                    mount_home: mount_home.is_some(),
                    shm_size: shm_size.is_some(),
                    base: base.is_some(),
                    arch: arch.is_some(),
                    engine_args: !engine_arg.is_empty(),
                    flagfile: flagfile.is_some(),
                    slurm_bridge: false,
                    dev: dev.is_some(),
                    script_langs: &[],
                },
            )?;
            let target = arch::ContainerTarget::new(resolved_engine, arch)?;

            // Ensure config exists (write default if first run)
            if cfg::read_active_config().is_none() {
                let cfg_path = cfg::config_path(scope);
                let new_cfg = Config {
                    default_env: None,
                    backend: Backend::Container(resolved_engine),
                };
                cfg::write_config(&cfg_path, &new_cfg)?;
            }

            // A dev env mounts a source tree the developer builds morloc from,
            // instead of pulling a release; everything else (engine, name, langs,
            // packages) is shared.
            // The chosen container base image (default heavy/ubuntu).
            let base_image = base.unwrap_or_default().image().to_string();
            if let Some(src) = dev {
                return container_new_dev(
                    scope, target, name, src, lang, system_package, conda_package,
                    dotfiles, mount_home, shm_size, cert_bundle, base_image, morloc_version,
                    no_init, set_default, &snapshots, flagfile.as_deref(), &engine_arg,
                );
            }

            // The container backend is requirement-derived: the env's image is
            // built from a generated Dockerfile that runs pixi inside, sharing the
            // native backend's lowering. There is no pull/recipe/base-image path.
            container_new_derived(
                scope, target, name, lang, system_package, conda_package, dotfiles,
                mount_home, shm_size, cert_bundle, base_image, morloc_version, local_runtime,
                no_init, set_default, &snapshots, flagfile.as_deref(), &engine_arg,
            )
        }

        // ---- run ----
        Cmd::Run { command, env, env_vars, env_file, engine_arg, flagfile, slurm_bridge } => {
            if command.is_empty() {
                return Err(ManagerError::NoCommand);
            }
            exec_in_env(verbose, env, env_vars, env_file, engine_arg, flagfile, false, command, slurm_bridge)
        }

        // ---- shell ----
        Cmd::Shell { env, env_vars, env_file, engine_arg, flagfile } => {
            exec_in_env(verbose, env, env_vars, env_file, engine_arg, flagfile, true, Vec::new(), false)
        }

        // ---- rm ----
        // rm always requires explicit names; it never operates on the default.
        Cmd::Rm { names, system } => {
            if system { check_system_write_access()?; }
            if names.is_empty() {
                return Err(ManagerError::EnvError("No environment names specified".to_string()));
            }
            // Capture current default env for post-removal feedback
            let was_default = environment::effective_default();
            // Attempt each removal; collect failures, continue past errors
            let mut failures: Vec<String> = Vec::new();
            for name in &names {
                // The closure yields the env's host-mounted home (if any) so the
                // success message can say what `rm` deliberately did NOT delete.
                let result: Result<(Option<String>, Scope)> = (|| {
                    // ENV-2: a name with files but no record is a remnant of a
                    // failed `new`; `rm` removes it.
                    environment::validate_env_name(name)?;
                    let remnant_scope = if system { vec![Scope::System] } else { vec![Scope::Local, Scope::System] }
                        .into_iter()
                        .find(|s| creating::remnant(*s, name) != creating::Remnant::None);
                    let found = if system { Ok(Scope::System) } else { cfg::find_env_scope(name) };
                    if let (Err(_), Some(scope)) = (&found, remnant_scope) {
                        if scope == Scope::System && !system {
                            check_system_write_access()?;
                        }
                        creating::remove_remnant(scope, name)?;
                        return Ok((None, scope));
                    }
                    let scope = found?;
                    if scope == Scope::System && !system {
                        check_system_write_access()?;
                    }
                    let ec = cfg::read_env_config(scope, name)
                        .map_err(|_| ManagerError::EnvironmentNotFound(name.to_string()))?;
                    // remove_environment clears the default tag if it matched.
                    // container_engine() is None for native envs, whose removal
                    // is purely file cleanup (no container/image to tear down).
                    environment::remove_environment(ec.backend.container_engine(), scope, name)?;
                    Ok((ec.mount_home.clone(), scope))
                })();
                match result {
                    Ok((mount_home, scope)) => {
                        if was_default.as_ref().is_some_and(|(n, s)| n == name && *s == scope) {
                            eprintln!("Removed environment: {name}. It was the default; \
                                       set a new one with: mim modify --env <name> --set-default");
                        } else {
                            eprintln!("Removed environment: {name}");
                        }
                        if let Some(h) = mount_home {
                            eprintln!("  Kept its host home: {h}");
                        }
                    }
                    Err(e) => failures.push(format!("{name}: {e}")),
                }
            }
            if !failures.is_empty() {
                eprintln!();
                eprintln!("Failed to remove {} environment(s):", failures.len());
                for f in &failures {
                    eprintln!("  {f}");
                }
                return Err(ManagerError::EnvError(format!(
                    "{} of {} removals failed",
                    failures.len(),
                    names.len()
                )));
            }
            Ok(())
        }

        // ---- nuke ----
        Cmd::Nuke { system, images, yes } => {
            let scope = if system { Scope::System } else { Scope::Local };
            let scope_label = if system { "system" } else { "local" };

            if system {
                check_system_write_access()?;
            }

            // Confirm before removing all environments
            let env_names = cfg::list_env_names(scope);
            if env_names.is_empty() {
                eprintln!("No {scope_label} environments found.");
                return Ok(());
            }

            if !yes {
                eprintln!("This will remove {} {scope_label} environment(s):", env_names.len());
                for n in &env_names {
                    eprintln!("  {n}");
                }
                if io::stdin().is_terminal() {
                    eprint!("Continue? [y/N] ");
                    io::stderr().flush().ok();
                    let mut answer = String::new();
                    io::stdin().read_line(&mut answer).ok();
                    if !matches!(answer.trim(), "y" | "yes" | "Y" | "YES") {
                        eprintln!("Aborted.");
                        return Ok(());
                    }
                } else {
                    return Err(ManagerError::EnvError(
                        "nuke requires --yes for non-interactive use".to_string(),
                    ));
                }
            }

            eprintln!("Removing all {scope_label} morloc environments...");

            // Collect env info before removal (configs are deleted during
            // removal). The engine is None for native envs (file-only cleanup).
            let mut env_list: Vec<(String, Option<ContainerEngine>, Option<String>)> = Vec::new();
            let mut base_images: Vec<(ContainerEngine, String)> = Vec::new();

            for name in cfg::list_env_names(scope) {
                if let Ok(ec) = cfg::read_env_config(scope, &name) {
                    if let (true, Some(engine)) = (images, ec.backend.container_engine()) {
                        base_images.push((engine, ec.base_image.clone()));
                        if let Some(ref orig) = ec.original_image {
                            base_images.push((engine, orig.clone()));
                        }
                    }
                    env_list.push((name, ec.backend.container_engine(), ec.mount_home.clone()));
                }
            }

            if env_list.is_empty() {
                eprintln!("No {scope_label} environments found.");
            } else {
                let mut removed = 0usize;
                let mut failures: Vec<String> = Vec::new();

                for (name, engine, mount_home) in &env_list {
                    eprintln!("Removing environment: {name}...");
                    match environment::remove_environment(*engine, scope, name) {
                        Ok(()) => {
                            eprintln!("  Removed: {name}");
                            if let Some(h) = mount_home {
                                eprintln!("  Kept its host home: {h}");
                            }
                            removed += 1;
                        }
                        Err(e) => {
                            eprintln!("  Failed: {name}: {e}");
                            failures.push(format!("{name}: {e}"));
                        }
                    }
                }

                eprintln!("Removed {removed} environment(s).");

                if !failures.is_empty() {
                    eprintln!();
                    eprintln!("Failed to remove {} environment(s):", failures.len());
                    for f in &failures {
                        eprintln!("  {f}");
                    }
                    return Err(ManagerError::EnvError(format!(
                        "{} of {} removals failed",
                        failures.len(),
                        env_list.len()
                    )));
                }
            }

            // Remove base images if --images
            let still_used = images_in_use();
            let removable = images_to_remove(&base_images, &still_used);
            let kept: HashSet<&String> =
                base_images.iter().map(|(_, i)| i).filter(|i| still_used.contains(*i)).collect();
            for img in kept {
                eprintln!("Keeping base image {img}: a remaining environment uses it.");
            }
            if !removable.is_empty() {
                eprintln!("Removing base images...");
                for (engine, img) in &removable {
                    let engine = *engine;
                    if container::image_exists_locally(engine, img) {
                        eprintln!("  Removing image: {img}...");
                        if container::remove_image(engine, img) {
                            eprintln!("  Removed: {img}");
                        } else {
                            eprintln!("  Failed to remove: {img}");
                        }
                    }
                }
            }

            // Hint about the other scope
            let other_scope = if system { Scope::Local } else { Scope::System };
            let other_envs = cfg::list_env_names(other_scope);
            if !other_envs.is_empty() {
                if system {
                    eprintln!(
                        "{} local environment(s) remain. Use: mim nuke",
                        other_envs.len()
                    );
                } else {
                    eprintln!(
                        "{} system environment(s) remain. Use: sudo mim nuke --system",
                        other_envs.len()
                    );
                }
            }

            Ok(())
        }

        // ---- ls ----
        Cmd::Ls { system, local } => {
            let show_local = !system || local;
            let show_system = !local || system;

            let local_envs = if show_local {
                environment::list_environments(Scope::Local, environment::default_in(Scope::Local).as_deref())
            } else {
                Vec::new()
            };
            let system_envs = if show_system {
                environment::list_environments(Scope::System, environment::default_in(Scope::System).as_deref())
            } else {
                Vec::new()
            };
            // ENV-2: remnants of a failed `new`, by scope.
            let scan = |show: bool, scope: Scope| if show { creating::list_remnants(scope) } else { Vec::new() };
            let (local_rem, system_rem) = (scan(show_local, Scope::Local), scan(show_system, Scope::System));
            let names = |v: &[(String, creating::Remnant)]| -> Vec<String> { v.iter().map(|(n, _)| n.clone()).collect() };
            let described = |v: &[(String, creating::Remnant)]| -> Vec<String> {
                v.iter()
                    .map(|(n, r)| match r {
                        creating::Remnant::Busy => format!("{n} (being created)"),
                        creating::Remnant::Unreadable => format!("{n} (left by a `mim new`; cannot inspect)"),
                        _ => format!("{n} (incomplete; `mim rm {n}` removes it)"),
                    })
                    .collect()
            };
            let (local_remnants, system_remnants) = (described(&local_rem), described(&system_rem));

            if json {
                #[derive(serde::Serialize)]
                struct LsOutput {
                    local: Vec<environment::EnvInfo>,
                    system: Vec<environment::EnvInfo>,
                    #[serde(skip_serializing_if = "Vec::is_empty")]
                    local_incomplete: Vec<String>,
                    #[serde(skip_serializing_if = "Vec::is_empty")]
                    system_incomplete: Vec<String>,
                }
                let output = LsOutput {
                    local: local_envs,
                    system: system_envs,
                    local_incomplete: names(&local_rem),
                    system_incomplete: names(&system_rem),
                };
                println!("{}", serde_json::to_string_pretty(&output).unwrap());
            } else {
                let total = local_envs.len() + system_envs.len();
                if !local_envs.is_empty() {
                    println!("Local environments:");
                    for e in &local_envs {
                        let default_mark = if e.is_default { " (default)" } else { "" };
                        let ver_mark = env_version_marker(e);
                        println!("  {}{}{}", e.name, ver_mark, default_mark);
                    }
                }
                if !system_envs.is_empty() {
                    if !local_envs.is_empty() {
                        println!();
                    }
                    println!("System environments:");
                    for e in &system_envs {
                        let default_mark = if e.is_default { " (default)" } else { "" };
                        let ver_mark = env_version_marker(e);
                        println!("  {}{}{}", e.name, ver_mark, default_mark);
                    }
                }
                for (label, list) in [("Local", &local_remnants), ("System", &system_remnants)] {
                    if !list.is_empty() {
                        println!();
                        println!("{label} remnants of a failed `mim new`:");
                        for r in list {
                            println!("  {r}");
                        }
                    }
                }
                if total == 0 && local_remnants.is_empty() && system_remnants.is_empty() {
                    println!("No environments found. Create one with: mim new");
                }
            }
            Ok(())
        }

        // ---- info ----
        Cmd::Info { name, system, packages } => {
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

        // ---- update ----
        // Rebuild an environment, optionally moving its morloc version. Settings
        // changes (packages/dotfiles/default) are `modify`, not `update`.
        Cmd::Update { env, morloc_version, latest, reinit, ignore_module_compat, engine_arg } => {
            let (env_name, env_scope, ec) = resolve_env_or_default(env)?;
            if !engine_arg.is_empty() {
                refuse(Substrate::of(ec.backend), Setting::EngineArgs)?;
            }
            if env_scope == Scope::System {
                check_system_write_access()?;
            }

            // A local-runtime env's compiler version tracks its adopted binary; there
            // is no release to move to. A bare `update` (re-adopt the rebuilt binary)
            // is fine and flows through rematerialize_env below, but an explicit
            // version move is rejected.
            if ec.is_local_runtime() && (latest || morloc_version.is_some()) {
                return Err(ManagerError::EnvError(format!(
                    "environment '{env_name}' uses a local runtime (--local-runtime); its \
                     morloc version tracks the adopted binary and cannot be moved to a \
                     release. Rebuild morloc, then run `mim update --env \
                     {env_name}` (no version) to re-adopt it."
                )));
            }

            // Version policy: --latest -> newest release; --morloc-version V -> V;
            // otherwise keep the env's current recorded version (error if none).
            let requested: Option<String> = if latest {
                None // None => resolve_release_tag() => newest release
            } else {
                match morloc_version {
                    Some(v) => Some(v),
                    None => Some(require_current_version(&ec, &env_name)?),
                }
            };

            // Refuse (env untouched) if the target compiler breaks an installed
            // module's morloc-version. Reuse any concrete version it resolved so
            // the gate and the rebuild cannot disagree on a "latest" target.
            let requested =
                gate_module_compat(env_scope, &env_name, &requested, ignore_module_compat)?
                    .or(requested);

            // --reinit repairs a stale/half-built env: everything derived from the
            // inputs goes, so materialization solves and builds it all again. A
            // one-shot build flag is a request for a build, not for whatever the
            // marker says about the last one.
            // DEP-4
            let lock = adopted_env_lock(&cfg::env_data_dir(env_scope, &env_name))?;
            if reinit {
                reset_for_reinit(&lock, env_scope, &env_name, &ec)?;
            } else if !engine_arg.is_empty() {
                clear_materialized_marker(env_scope, &env_name, &ec);
            }

            rematerialize_env(&lock, env_scope, &env_name, &[], requested, &engine_arg, verbose)?;
            drop(lock);
            report_rematerialized(ec.backend.is_native(), &env_name);
            // Surface a broken conda extra (unresolved shared libs) LOUDLY now,
            // rather than leaving it to be discovered by running the tool.
            doctor::warn_unloadable_extras(env_scope, &env_name, &ec);
            Ok(())
        }

        // ---- modify ----
        // Change an environment's settings without moving its morloc version.
        Cmd::Modify {
            env,
            env_name: new_name,
            lang,
            no_lang,
            system_packages_file,
            no_system_packages_file,
            conda_packages_file,
            no_conda_packages_file,
            modules_file,
            no_modules_file,
            dotfiles,
            no_dotfiles,
            mount_home,
            no_mount_home,
            shm_size,
            no_shm_size,
            flagfile,
            no_flagfile,
            cert_bundle,
            no_cert_bundle,
            base,
            set_default,
            unset_default,
            system,
        } => {
            // ---- Argument validation (no filesystem) ----
            // `None` = leave the SHM size alone; `Some(v)` = store v, the
            // `--no-` form storing the default.
            let shm_size_change: Option<String> = match (&shm_size, no_shm_size) {
                (Some(raw), _) => Some(types::parse_shm_size(raw).map_err(ManagerError::EnvError)?),
                (None, true) => Some(types::DEFAULT_SHM_SIZE.to_string()),
                (None, false) => None,
            };
            if system && !(set_default || unset_default) {
                return Err(ManagerError::EnvError(
                    "--system applies only to --set-default / --unset-default (the \
                     machine-wide default); an environment's scope is fixed when it is \
                     created".to_string(),
                ));
            }
            // Read the package files up front so a bad path aborts before any side
            // effect. `None` = neither flag passed = leave that list unchanged;
            // `Some` replaces the stored list for that source, and the `--no-` form
            // replaces it with the empty list.
            let system_from_file = match (&system_packages_file, no_system_packages_file) {
                (Some(path), _) => Some(read_package_file(path)?),
                (None, true) => Some(Vec::new()),
                (None, false) => None,
            };
            let conda_from_file = match (&conda_packages_file, no_conda_packages_file) {
                (Some(path), _) => Some(read_package_file(path)?),
                (None, true) => Some(Vec::new()),
                (None, false) => None,
            };
            // The flag file is validated up front for the same reason; it is
            // copied, not re-rendered, so the read is a check.
            if let Some(f) = &flagfile {
                cfg::read_flag_file(std::path::Path::new(f))?;
            }
            let touches_flags = flagfile.is_some() || no_flagfile;
            // Module-pin snapshots are deposited (not solved / not a rebuild);
            // read them up front so a bad path aborts before any side effect.
            let module_snapshots = read_snapshot_files(&modules_file)?;
            // Removals name a deposited file, not a host path; reject a path-shaped
            // argument here rather than letting it escape the snapshots directory.
            validate_snapshot_removals(&no_modules_file)?;
            // apt is container-only; conda works on every backend, so the native
            // rejection below keys on apt alone.
            let touches_apt = system_from_file.is_some();
            let touches_packages = touches_apt || conda_from_file.is_some();
            let will_rebuild = !lang.is_empty()
                || no_lang
                || touches_packages
                || cert_bundle.is_some()
                || no_cert_bundle
                || base.is_some();
            // Everything except the default pointer lives in the environment's
            // own trees; one list so the scope guard below cannot miss a flag.
            let changes_env = new_name.is_some()
                || will_rebuild
                || dotfiles.is_some()
                || no_dotfiles
                || mount_home.is_some()
                || no_mount_home
                || shm_size_change.is_some()
                || touches_flags
                || !module_snapshots.is_empty()
                || !no_modules_file.is_empty();
            if !changes_env && !set_default && !unset_default {
                return Err(ManagerError::EnvError(
                    "nothing to modify: pass --env-name, --set-default, --unset-default, \
                     --dotfiles, --mount-home, --shm-size, --flagfile, --lang, --cert-bundle, \
                     --base, --system-packages-file, --conda-packages-file, or --modules-file \
                     (each of which has a --no-<flag> form that clears it)".to_string(),
                ));
            }

            let (env_name, env_scope, mut ec) = resolve_env_or_default(env)?;

            // ---- Validation that needs the resolved env, done BEFORE any side
            //      effect so an invalid request never leaves partial changes. ----
            // A rename moves the directories a live serve is running out of and
            // retires the container name it was launched under.
            if let Some(new) = &new_name {
                environment::validate_rename(env_scope, &env_name, new, &ec)?;
                require_not_serving(env_scope, &env_name, ec.backend, format!(
                    "environment '{env_name}' is being served; stop it first with \
                     'mim stop --env {env_name}', then rename it."
                ))?;
            }
            // Only apt packages are container-only; conda packages land in the
            // pixi solve, which the native backend has too.
            // Rejected in both directions: clearing a setting the backend
            // cannot hold would buy a guaranteed no-op at the price of a rebuild.
            let substrate = Substrate::of(ec.backend);
            if touches_apt {
                refuse(substrate, Setting::SystemPackages)?;
            }
            if base.is_some() {
                refuse(substrate, Setting::Base)?;
            }
            if dotfiles.is_some() || no_dotfiles {
                refuse(substrate, Setting::Dotfiles)?;
            }
            // `--no-mount-home` clears the mount and returns the env to its own
            // home; a value is a path, resolved (and created) before any side
            // effect runs. Every value is taken as a path -- there is no word
            // that means "no mount", since any such word would be a directory
            // name someone could legitimately choose.
            let mount_home_change: Option<Option<String>> = match &mount_home {
                None if no_mount_home => {
                    refuse(substrate, Setting::MountHome)?;
                    Some(None)
                }
                None => None,
                // Checked against the data directory the env will have once a
                // rename in the same command has run.
                Some(raw) => Some(Some(resolve_mount_home(
                    raw,
                    ec.backend.container_engine(),
                    env_scope,
                    &cfg::env_data_dir(env_scope, new_name.as_deref().unwrap_or(&env_name)),
                )?)),
            };
            if shm_size_change.is_some() {
                refuse(substrate, Setting::ShmSize)?;
            }
            if touches_flags {
                refuse(substrate, Setting::Flagfile)?;
            }
            // A dotfiles copy into a mounted host home would overwrite the user's
            // own files there (their real ~/.bashrc, if they mounted a real home),
            // so the two are exclusive on a configured env as well as on one
            // command line.
            if dotfiles.is_some() && ec.mount_home.is_some() {
                return Err(ManagerError::EnvError(format!(
                    "environment '{env_name}' mounts a host home ({}); --dotfiles would \
                     overwrite files in it. Edit that directory directly, or clear the \
                     mount with --no-mount-home.",
                    ec.mount_home.as_deref().unwrap_or_default()
                )));
            }
            if set_default && system && env_scope != Scope::System {
                return Err(ManagerError::EnvError(format!(
                    "environment '{env_name}' is local; only a system-scope environment \
                     can be the machine-wide default. Omit --system to set your personal default."
                )));
            }
            // A removal that removes nothing is a misunderstanding worth naming:
            // left alone it reports success at undoing something that was never
            // set.
            let nothing_to_remove = |what: &str, fix: &str| {
                Err(ManagerError::EnvError(format!(
                    "environment '{env_name}' has no {what}, so there is nothing to \
                     remove. {fix}"
                )))
            };
            if no_lang && cfg::read_env_inputs(env_scope, &env_name)?.lang_pins.is_empty() {
                return nothing_to_remove(
                    "pinned languages",
                    "Its languages are already provisioned on demand at `morloc make`.",
                );
            }
            if no_system_packages_file && ec.system_packages.is_empty() {
                return nothing_to_remove("apt packages", "Its apt package list is already empty.");
            }
            if no_conda_packages_file && ec.conda_packages.is_empty() {
                return nothing_to_remove(
                    "conda packages",
                    "Its conda package list is already empty.",
                );
            }
            if no_cert_bundle && ec.cert_bundle.is_none() {
                return nothing_to_remove(
                    "corporate CA bundle configured",
                    "It already trusts only the public roots.",
                );
            }
            if no_mount_home && ec.mount_home.is_none() {
                return nothing_to_remove(
                    "host home mounted",
                    "It already uses its own home.",
                );
            }
            if no_shm_size && ec.shm_size == types::DEFAULT_SHM_SIZE {
                return nothing_to_remove(
                    "custom shared memory size",
                    &format!("It already uses the default ({}).", types::DEFAULT_SHM_SIZE),
                );
            }
            if no_flagfile && !cfg::env_flags_yaml_path(env_scope, &env_name).is_file() {
                return nothing_to_remove(
                    "engine flag file",
                    "Its engine runs with no extra flags already.",
                );
            }
            // Clearing a default only ever clears THIS environment's: refuse when
            // the recorded default names someone else, rather than silently
            // dropping a default the user did not mean to touch.
            if unset_default {
                let write_scope = if system { Scope::System } else { Scope::Local };
                let recorded = cfg::read_config::<Config>(&cfg::config_path(write_scope))
                    .ok()
                    .and_then(|c| c.default_env);
                match recorded.as_deref() {
                    Some(n) if n == env_name => {}
                    Some(other) => {
                        let which = if system { "system" } else { "personal" };
                        return Err(ManagerError::EnvError(format!(
                            "environment '{env_name}' is not your {which} default \
                             ('{other}' is); --unset-default clears only this \
                             environment's default status."
                        )));
                    }
                    None => {
                        let which = if system { "system" } else { "personal" };
                        return Err(ManagerError::EnvError(format!(
                            "no {which} default environment is set, so there is nothing \
                             for --unset-default to clear."
                        )));
                    }
                }
            }
            // Any write into a system-scope env's own data/config (dotfiles copy,
            // package/lang edits + rebuild, pin-file removal) needs root. A
            // personal (local) set-default does not, and is handled in its own
            // block below.
            if changes_env {
                require_env_writable(env_scope, &env_name, "`mim modify`")?;
            }
            // The machine-wide default is root's to change; checked after every
            // other validation, so a request that is wrong anyway says why, and
            // before any change runs.
            if system {
                check_system_write_access()?;
            }
            // `modify` rebuilds at the environment's CURRENT version, so a rebuild
            // needs one to exist. Resolve it here, before the first side effect.
            // The rollback below covers only a failed `rematerialize_env`, so a
            // check that returned early after the certificates were re-materialized
            // or the new settings persisted would leave the environment holding
            // state that was never built -- and every later operation, including
            // the in-env agent's make-time solve, would start from it.
            let rebuild_version = will_rebuild
                .then(|| require_current_version(&ec, &env_name))
                .transpose()?;

            // Cert bundle: preflight + materialize up front so an invalid bundle
            // aborts here -- before set-default / dotfiles run -- honoring the
            // validate-before-side-effect contract. Snapshot the prior cert files
            // first so a later rebuild failure can restore them exactly. The
            // snapshot restores absence as well as content, so it covers the
            // removal path too.
            let cert_snapshot = (cert_bundle.is_some() || no_cert_bundle)
                .then(|| cert::snapshot_certs(env_scope, &env_name));
            let cert_prepared = match &cert_bundle {
                Some(src) => cert::prepare_for_env(env_scope, &env_name, Some(src))?,
                None => None,
            };

            // ---- Side effects (all inputs validated) ----
            // 0. rename: runs first so every later step, and every message,
            //    addresses the environment by its new name. Whatever the
            //    validation above materialized into the env directories (the
            //    certificates) moves with them.
            let env_name = match &new_name {
                Some(new) => {
                    ec = environment::rename_environment(env_scope, &env_name, new, &ec)?;
                    match environment::effective_default_env_name() {
                        Some(d) if d == *new => {
                            eprintln!("Renamed environment '{env_name}' to '{new}' (still the default).")
                        }
                        _ => eprintln!("Renamed environment '{env_name}' to '{new}'."),
                    }
                    new.clone()
                }
                None => env_name,
            };
            // 1. set-default / unset-default (pure metadata, no rebuild): personal
            //    (local) by default, machine-wide with --system (root).
            if set_default {
                let write_scope = if system { Scope::System } else { Scope::Local };
                environment::set_default_environment(&env_name, write_scope)?;
                if system {
                    eprintln!("Set '{env_name}' as the system default environment.");
                } else {
                    eprintln!("Set '{env_name}' as your default environment.");
                }
            }
            if unset_default {
                let write_scope = if system { Scope::System } else { Scope::Local };
                environment::clear_default_environment(write_scope)?;
                if system {
                    eprintln!("'{env_name}' is no longer the system default environment.");
                } else {
                    eprintln!("'{env_name}' is no longer your default environment.");
                }
                // A personal default shadows the system one, so clearing it hands
                // the answer back to the system config rather than leaving none.
                // Say which, so "unset" is never mistaken for "no default now".
                match environment::effective_default_env_name() {
                    Some(fallback) => eprintln!(
                        "Commands with no --env now use '{fallback}' (the system default)."
                    ),
                    None => eprintln!("Commands now need an explicit --env."),
                }
            }

            // 2. dotfiles: copy into (or retract from) the env-owned home; no
            //    rebuild. Removal takes back only files still byte-identical to
            //    what was copied, so anything edited in the env stays the user's.
            if let Some(src) = &dotfiles {
                let data_dir = cfg::env_data_dir(env_scope, &env_name);
                apply_dotfiles(ec.backend.container_engine(), &data_dir, src)?;
            }
            if no_dotfiles {
                let data_dir = cfg::env_data_dir(env_scope, &env_name);
                let report = dotfiles::forget(&data_dir)?;
                eprintln!(
                    "Removed {} dotfile(s) copied from {} out of '{env_name}'.",
                    report.removed, report.source
                );
                if !report.kept.is_empty() {
                    eprintln!(
                        "Kept {} file(s) edited since they were copied: {}",
                        report.kept.len(),
                        report.kept.join(", ")
                    );
                }
            }

            // 2a. mounted home: pure metadata (the mount happens at run time), so
            //     no rebuild. Clearing it leaves the host directory in place.
            if let Some(change) = mount_home_change {
                ec.mount_home = change;
                cfg::write_env_config(env_scope, &env_name, &ec)?;
                match &ec.mount_home {
                    Some(p) => eprintln!("Environment '{env_name}' now uses host home {p}."),
                    None => eprintln!(
                        "Environment '{env_name}' now uses its own home; the host \
                         directory was left in place."
                    ),
                }
            }

            // 2a'. shared memory size: pure metadata read at run time, so no
            //      rebuild; the next `mim run`/`start`/`shell` picks it up.
            if let Some(size) = shm_size_change {
                ec.shm_size = size;
                cfg::write_env_config(env_scope, &env_name, &ec)?;
                eprintln!(
                    "Environment '{env_name}' now gives its container {} of shared memory.",
                    ec.shm_size
                );
            }

            // 2a''. engine flag file: replaced whole or removed; read at the next
            //       launch (`run`/`start` phases) or the next image build (`build`,
            //       which the cache key notices), so no rebuild here.
            if let Some(f) = &flagfile {
                install_env_flagfile(env_scope, &env_name, Some(f))?;
                let has_build = !cfg::read_flag_config(env_scope, &env_name)?
                    .materialize(Phase::Build, ec.engine()?)
                    .is_empty();
                if has_build {
                    eprintln!(
                        "Its build flags apply at the next image build: `mim update --env {env_name}`."
                    );
                }
            }
            if no_flagfile {
                cfg::remove_flag_config(env_scope, &env_name)?;
                eprintln!("Removed the engine flag file of '{env_name}'.");
            }

            // 2b. module-pin snapshots: deposit for on-demand resolution; no
            //     rebuild, no install (the compiler pulls modules at build time).
            //     Removals run FIRST so re-depositing a file under a name being
            //     removed in the same command is an update, not a delete.
            if !no_modules_file.is_empty() {
                let data_dir = cfg::env_data_dir(env_scope, &env_name);
                let unpinned = remove_snapshot_files(&data_dir, &no_modules_file)?;
                eprintln!(
                    "Removed {} module snapshot file(s) from '{env_name}'.",
                    no_modules_file.len()
                );
                if !unpinned.is_empty() {
                    eprintln!(
                        "Warning: {} module(s) are no longer pinned and will resolve at \
                         latest: {}",
                        unpinned.len(),
                        unpinned.join(", ")
                    );
                }
            }
            if !module_snapshots.is_empty() {
                let data_dir = cfg::env_data_dir(env_scope, &env_name);
                deposit_snapshot_files(&data_dir, &module_snapshots)?;
                eprintln!(
                    "Deposited {} module snapshot file(s) into '{env_name}'.",
                    module_snapshots.len()
                );
            }

            // 3. Build-affecting changes (system packages, language pins) + rebuild.
            //    rematerialize_env reads the stored config/inputs from disk, so the
            //    new values must be persisted BEFORE it runs -- but a failed rebuild
            //    ROLLS BACK to the prior config/inputs, so a package or pin that
            //    breaks the build (e.g. a typo) is never left stored to re-break
            //    every later operation. (`new` needs no rollback: it persists only
            //    after a successful build.)
            if let Some(keep) = rebuild_version {
                // DEP-4, ENV-8
                let data_dir = cfg::env_data_dir(env_scope, &env_name);
                let lock = adopted_env_lock(&data_dir)?;
                let prev_ec = ec.clone();
                let prev_inputs = cfg::read_env_inputs(env_scope, &env_name)?;
                // Snapshot the requirements-store artifacts the rebuild's prime step
                // overwrites (toolchain pins + conda extras) BEFORE it runs, so a
                // failed rebuild restores them exactly -- like the cert snapshot.
                let req_snapshot = envstore::EnvContext::new(&data_dir).snapshot_requirements();
                // The manifest and lock too: a failed rebuild has already re-solved
                // them for the new config, and the make-time agent solves whatever
                // lock it finds against the rolled-back store. Restoring the pair
                // makes the next `pixi install --locked` return the prefix to the
                // world the store describes.
                let pixi_snapshot = snapshot_pixi_files(&data_dir.join("pixi"));

                // Each file is the env's whole list for its source; edit and
                // re-apply to change it.
                if let Some(list) = system_from_file {
                    ec.system_packages = list;
                }
                if let Some(list) = conda_from_file {
                    ec.conda_packages = list;
                }
                // Apply the CA bundle materialized during validation. Its new
                // certs change the solve/image cache key, so the rebuild re-runs.
                let cert_changed = cert_prepared.is_some() || no_cert_bundle;
                if let Some(p) = cert_prepared {
                    p.apply_to(&mut ec);
                }
                // Drop a CA bundle: forget the source and delete only the two
                // files mim itself materialized. The recorded source path is a
                // host file (often under /etc) that mim never owned, so it is
                // never followed or removed. Nothing is un-installed in place --
                // the rebuild below simply does not put the certs back: the
                // container image is rendered without the COPY / ENV, and the
                // native activation is recaptured with no cert vars.
                if no_cert_bundle {
                    cert::forget_bundle(env_scope, &env_name)?;
                    ec.cert_bundle = None;
                    ec.cert_fingerprints = Vec::new();
                }
                // Switch the container base image; rematerialize_env reads it back.
                if let Some(b) = base {
                    ec.base_image = b.image().to_string();
                }
                // Persist the mutated config once (rematerialize_env reads it from
                // disk).
                if touches_packages || cert_changed || base.is_some() {
                    cfg::write_env_config(env_scope, &env_name, &ec)?;
                }
                // `--no-lang` writes the empty pin set: a legal state in which the
                // env keeps no baseline toolchain and languages are provisioned on
                // demand at `morloc make`.
                if !lang.is_empty() || no_lang {
                    let pins = parse_lang_pins(&lang);
                    cfg::write_env_inputs(env_scope, &env_name, &EnvInputs { lang_pins: pins })?;
                }

                // Rebuild at the CURRENT morloc version; `modify` never moves it.
                match rematerialize_env(&lock, env_scope, &env_name, &[], Some(keep), &[], verbose) {
                    Ok(()) => {
                        drop(lock);
                        report_rematerialized(ec.backend.is_native(), &env_name);
                        // `modify --conda-packages` is the usual way a broken extra
                        // enters an env; warn LOUDLY now if one doesn't load.
                        doctor::warn_unloadable_extras(env_scope, &env_name, &ec);
                    }
                    Err(e) => {
                        // Roll back config, inputs, the re-materialized cert files,
                        // AND the requirements-store artifacts the rebuild primed from
                        // the new config (toolchain pins + conda extras), so a broken
                        // build leaves no stored state that re-breaks later operations
                        // -- including the in-env agent's make-time solve, which reads
                        // toolchain.json/extras.json.
                        let _ = cfg::write_env_config(env_scope, &env_name, &prev_ec);
                        let _ = cfg::write_env_inputs(env_scope, &env_name, &prev_inputs);
                        if let Some(snap) = &cert_snapshot {
                            let _ = cert::restore_certs(env_scope, &env_name, snap);
                        }
                        restore_pixi_files(&pixi_snapshot);
                        let _ = envstore::EnvContext::new(&data_dir).restore_requirements(&req_snapshot);
                        forget_agent_solve(env_scope, &env_name);
                        drop(lock);
                        return Err(e);
                    }
                }
            }
            Ok(())
        }
        // ---- freeze ----
        Cmd::Freeze { env, tag, save, slim, force } => {
            let (env_name, env_scope, ec) = resolve_env_or_default(env)?;
            if ec.is_dev() {
                return Err(ManagerError::EnvError(format!(
                    "environment '{env_name}' is a dev environment: its behavior depends on a \
                     mutable host source mount, so it cannot be frozen into a reproducible \
                     artifact. Freeze a release env instead."
                )));
            }
            if ec.is_local_runtime() {
                return Err(ManagerError::EnvError(format!(
                    "environment '{env_name}' uses a local runtime (--local-runtime): its \
                     compiler is an unreleased local build, so it cannot be frozen into a \
                     reproducible artifact. Freeze a release env instead."
                )));
            }
            if let Some(ref h) = ec.mount_home {
                // The mount is a run-time bind, not an image layer: a freeze is
                // reproducible without it, but the frozen artifact runs against
                // its own home, not this one.
                eprintln!(
                    "Warning: environment '{env_name}' mounts the host home {h}, which the \
                     frozen artifact will not carry. Anything it needs from that directory \
                     must be baked in or supplied where the freeze is restored."
                );
            }
            if ec.backend.is_native() {
                return Err(ManagerError::FreezeError(format!(
                    "environment '{env_name}' uses the native backend; freezing a native \
                     environment is not yet supported (a native freeze is a multi-platform \
                     pixi lock, not a container image). Freeze a container environment instead."
                )));
            }
            let engine = ec.engine()?;
            freeze::check_engine(engine)?;
            // Detect the version from the container binary for sanity check.
            // The morloc binary can't report prerelease tags (stack limitation),
            // so if major.minor.patch match, keep the recorded version which has
            // the full tag from the image.
            eprintln!("Detecting morloc version from image...");
            let detected = environment::detect_morloc_version(ec.engine()?, ec.active_image())?;
            let ver = if let Some(ref recorded) = ec.morloc_version {
                if recorded.major == detected.major
                    && recorded.minor == detected.minor
                    && recorded.patch == detected.patch
                {
                    recorded.clone()
                } else {
                    eprintln!(
                        "Warning: recorded morloc version ({}) does not match image ({}).",
                        recorded, detected
                    );
                    detected
                }
            } else {
                detected
            };
            let data_dir = cfg::env_data_dir(env_scope, &env_name);
            let image = ec.active_image().to_string();
            // A tag that says what it is and does not collide with the
            // environment image it is built on.
            let suffix = if slim { "-slim" } else { "" };
            let tag = tag.unwrap_or_else(|| {
                format!("morloc-{}:{}{suffix}", environment::image_repo_component(&env_name), ver)
            });
            let slim_base = slim.then(|| freeze::SlimBase {
                base_image: &ec.base_image,
                system_packages: &ec.system_packages,
            });
            let flags = cfg::read_flag_config(env_scope, &env_name)?;
            let platform = ec.oci_arch()?;
            // FRZ-4: the environment is only read; the detected version labels
            // the image and is not written back.
            freeze::freeze_environment(
                env_scope, &env_name, ver, engine, &image,
                &data_dir.to_string_lossy(), &tag, save.as_deref(), slim_base, &flags,
                &ec.shm_size, platform, force, verbose,
            )
        }

        // ---- start ----
        Cmd::Start { env, mcp, auth_token, expose, allow_plaintext, allow_no_auth, unsafe_serve, eval_allow_no_auth, port, env_vars, env_file, engine_arg, flagfile, force, advertise_host } => {
            let (env_name, env_scope, ec) = resolve_env_or_default(env)?;
            // The serve record that stop/logs/status find it by lives in the
            // environment's config tree.
            require_env_writable(env_scope, &env_name, "`mim start`")?;
            if ec.is_dev() {
                return Err(ManagerError::EnvError(format!(
                    "environment '{env_name}' is a dev environment; serving one is not yet \
                     supported (the serve path assumes a baked runtime). Use \
                     `mim run --env {env_name} -- ...` to exercise it."
                )));
            }
            // Refuse to replace a live serve -- dispatch on the STORED handle so a
            // serve of this env by either backend is detected; --force tears the
            // old one down first so nothing is stranded. A record with no handle is
            // still probed via the env's backend, so a container serve is not
            // silently replaced.
            serve::state::clear_for_start(env_scope, &env_name, &ec, force, verbose)?;
            // Backend-neutral orchestration: WHAT to serve (a --mcp one-off or the
            // exposed set) + the port. One listener serves both adapters; MCP
            // defaults to 9000, API-only to 8080, auto-picking a free port.
            let spec = resolve_serve_spec(&ec, env_scope, &env_name, &mcp)?;
            let eval_on = spec.eval_allow.is_some();
            let serves_mcp = !spec.mcp.is_empty() || eval_on;
            let serves_api = !spec.api.is_empty() || eval_on;
            let default_port: u16 = if serves_mcp { 9000 } else { 8080 };
            let (host_port, container_port) = match port {
                Some(p) => p,
                None => {
                    let bind_ip = if expose { "0.0.0.0" } else { "127.0.0.1" };
                    let p = find_free_host_port(default_port, 100, bind_ip)?;
                    if p != default_port {
                        eprintln!("Port {default_port} is in use; serving on {p} instead (override with -p).");
                    }
                    (p, p)
                }
            };
            let user_env = collect_env_vars(&env_vars, env_file.as_deref())?;
            refuse_serve_auth_vars(&user_env)?;
            let token = resolve_mcp_token(auth_token);

            // Backend-dispatched launch (container image vs detached host nexus);
            // the record + client config below are shared.
            let req = ServeRequest {
                spec, host_port, container_port, user_env,
                expose, allow_plaintext, allow_no_auth, unsafe_serve,
                eval_allow_no_auth, engine_args: engine_arg, flagfile, token, verbose,
            };
            let env = runner::ResolvedEnv { name: env_name.clone(), scope: env_scope, ec };
            let ServeOutcome { handle, url_host: this_host, token: eff_token } =
                runner::runner_for(&env.ec).serve(&env, &req)?;
            // A pasteable URL must work as printed. The machine's own name is
            // a guess at what an off-box client can resolve (a container ID,
            // inside a container), so it is offered, never printed as the URL.
            let url_host = advertise_host.unwrap_or_else(|| "127.0.0.1".to_string());
            if expose && url_host == "127.0.0.1" {
                eprintln!(
                    "  Off this machine, replace 127.0.0.1 with an address of it the client \
                     can reach (it calls itself '{this_host}'), or pass --advertise-host."
                );
            }

            if serves_mcp {
                eprintln!("  MCP:  http://{url_host}:{host_port}/mcp");
            }
            if serves_api {
                eprintln!("  API:  http://{url_host}:{host_port}/call/<module>/<command>");
            }
            // Record what we launched + how (the handle) so stop/logs/status act
            // on the real target regardless of the env's current backend.
            // A serve nothing records is one stop/logs/status cannot find, so a
            // failed write takes the serve down rather than leave it untracked.
            let record = ServeRuntime {
                mcp: req.spec.mcp.clone(),
                api: req.spec.api.clone(),
                eval: eval_on,
                host: url_host.clone(),
                port: host_port,
                token_required: eff_token.is_some(),
                handle: Some(handle.clone()),
            };
            if let Err(e) = cfg::write_serve_runtime(env_scope, &env_name, &record) {
                let _ = stop_by_handle(&handle, verbose);
                return Err(e);
            }
            if serves_mcp {
                // The mcpServers entry name: the one-off program, else the env.
                let cfg_name = mcp.unwrap_or_else(|| env_name.clone());
                print_http_mcp_config(&cfg_name, &url_host, host_port, eff_token.as_deref());
            }
            Ok(())
        }

        // ---- stop ----
        Cmd::Stop { env, forget } => {
            let (env_name, env_scope, ec) = resolve_env_or_default(env)?;
            require_env_writable(env_scope, &env_name, "`mim stop`")?;
            stop_serve(env_scope, &env_name, &ec, forget, verbose)
        }

        // ---- logs ----
        Cmd::Logs { env, follow } => {
            // Native serve: if the resolved/default env is serving natively, tail
            // its host logfile. Falls through to the container path otherwise.
            if let Ok((en, sc, _)) = resolve_env_or_default(env.clone()) {
                if let Some(rt) = cfg::read_serve_runtime(sc, &en) {
                    if matches!(rt.handle, Some(ServeHandle::Native { .. })) {
                        let log_path = cfg::env_data_dir(sc, &en).join("logs").join("serve.log");
                        return tail_file(&log_path, follow);
                    }
                }
            }
            let (container_name, engine, logs_dir) = if let Some(ref n) = env {
                let (env_name, scope, ec) = resolve_env_or_default(Some(n.clone()))?;
                // A live native serve was already handled above via its handle;
                // a native env reaching here is not serving, so there are no
                // container logs to show (report that rather than an engine error).
                let engine = ec.backend.container_engine().ok_or_else(|| {
                    ManagerError::EnvError(format!("No serve running for environment '{n}'"))
                })?;
                // The recorded name, not one derived from the caller: a serve
                // started by root (a system environment) is named after its
                // starter.
                let cname = match cfg::read_serve_runtime(scope, &env_name)
                    .and_then(|rt| rt.handle)
                {
                    Some(ServeHandle::Container { name, .. }) => name,
                    _ => serve::serve_container_name(n),
                };
                match serve::state::container_serve_probe(engine, &cname) {
                    container::Probe::Present => {}
                    container::Probe::Absent => {
                        return Err(ManagerError::EnvError(format!(
                            "No serve container running for environment '{n}'{}",
                            sudo_hint()
                        )))
                    }
                    container::Probe::Unknown(why) => {
                        return Err(ManagerError::EnvError(format!(
                            "cannot tell whether environment '{n}' is serving: {why}."
                        )))
                    }
                }
                (cname, engine, cfg::env_data_dir(scope, &env_name).join("logs"))
            } else {
                let (cname, engine) = find_running_serve_container()?;
                // Resolve the env's data dir for its captured daemon logs; fall
                // back to the Local scope if the env can't be resolved (display
                // only -- worst case the per-daemon logs are simply omitted).
                let env_name = serve::env_name_from_container(&cname).to_string();
                let logs_dir = match resolve_env_or_default(Some(env_name.clone())) {
                    Ok((en, sc, _)) => cfg::env_data_dir(sc, &en).join("logs"),
                    Err(_) => cfg::env_data_dir(Scope::Local, &env_name).join("logs"),
                };
                (cname, engine, logs_dir)
            };
            // Surface the router-captured per-daemon stderr first (startup
            // crashes that the engine's own container logs may not show), then
            // the container's own logs. Snapshot regardless of --follow so it is
            // shown even when the engine `logs -f` below blocks.
            serve::dump_err_files(&logs_dir)?;
            // Apptainer has no `logs` subcommand: instances write to per-name
            // log files under ~/.apptainer/instances/logs/.... Hand this off
            // to serve.rs which knows the path layout.
            if matches!(engine, ContainerEngine::Apptainer) {
                return serve::apptainer_logs(&container_name, follow);
            }
            let exe = container::engine_executable(engine);
            let mut cmd_args = vec!["logs"];
            if follow {
                cmd_args.push("-f");
            }
            cmd_args.push(&container_name);
            // Log content is the primary data of this command, so both the
            // container's original stdout and stderr should go to our stdout.
            // docker/podman logs preserves the original stream split; we merge
            // them so that `mim logs | grep ERROR` works.
            let stdout_handle = std::io::stdout();
            let status = std::process::Command::new(exe)
                .args(&cmd_args)
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::from(stdout_handle))
                .status()
                .map_err(|e| ManagerError::EnvError(format!("Failed to run {exe} logs: {e}")))?;
            if !status.success() {
                return Err(ManagerError::EngineError {
                    engine,
                    code: status.code().unwrap_or(1),
                    stderr: String::new(),
                });
            }
            Ok(())
        }

        // ---- eval ----
        Cmd::Eval { expr, env, port, auth_token } => {
            let (env_name, scope, ec) = resolve_env_or_default(env)?;
            // Backend-neutral: eval is an HTTP client, and a native serve is as
            // valid a target as a container one.
            if env_serve_probe(scope, &env_name, ec.backend) == container::Probe::Absent {
                return Err(ManagerError::EnvError(format!(
                    "No server running for '{env_name}'. Start with: mim start --env {env_name}"
                )));
            }
            let rt = cfg::read_serve_runtime(scope, &env_name);
            eval_against_serve(&env_name, &expr, port, auth_token, rt.as_ref())
        }

        // ---- install ----
        Cmd::Install { src, env, engine_arg, flagfile } => {
            // Resolve the target environment up front so the program's declared
            // dependencies can be provisioned into it BEFORE it is built.
            let (env_name, scope, ec) = resolve_env_or_default(env)?;
            require_env_writable(scope, &env_name, "`mim install`")?;
            // ENV-9: installing keeps the env's morloc version; an env without
            // one is refused rather than provisioned at the latest release. A
            // local-runtime env's version is its adopted compiler's, whatever
            // is requested.
            let keep_version = if ec.is_local_runtime() {
                current_version_tag(&ec)
            } else {
                Some(require_current_version(&ec, &env_name)?)
            };

            // 1. Resolve the program's env requirements without building it
            //    (frontend only). A directory is a package whose entry is its
            //    main.loc; a bare file is the entry itself.
            let is_dir = std::path::Path::new(&src).is_dir();
            let envspec_target = if is_dir {
                std::path::Path::new(&src)
                    .join("main.loc")
                    .to_string_lossy()
                    .to_string()
            } else {
                src.clone()
            };
            let dry = capture_envspec(
                (env_name.clone(), scope, ec.clone()),
                &envspec_target,
                engine_arg.clone(),
                flagfile.clone(),
                verbose,
            )?;

            // Python local (filesystem-path) deps are provisioned AFTER the build:
            // they are runtime-only (the pool build does not import them) and the
            // build hook snapshots them into the environment as the program
            // installs. Hold them back from the pre-build solve; registry deps
            // that the build needs to compile stay.
            let has_py_locals = localdeps::has_py_locals(&dry);
            let mut dry = dry;
            localdeps::strip_py_locals(&mut dry);

            // 2. Re-materialize so the module closure's package.yaml deps are in
            //    pixi before the build. The dry spec is ephemeral -- once the
            //    program builds, `morloc make --install` writes its real
            //    envspec.json, which gather_env_specs picks up from then on.
            //    Keep the env's current morloc version -- installing a module must
            //    never bump the toolchain out from under it.
            // DEP-4
            rematerialize_env(
                &adopted_env_lock(&cfg::env_data_dir(scope, &env_name))?,
                scope, &env_name, &[dry], keep_version.clone(), &[], verbose,
            )?;

            // 3. Build + install into the now-complete environment. Step 2 may
            //    have rebuilt the image, so re-read the config.
            //    A directory routes through `morloc install --build <dir>` (reads
            //    package metadata, installs by module name); a bare file through
            //    `morloc make --install <src>`. Either way the installed program
            //    is named after its module, not the source file.
            let ec = cfg::read_env_config(scope, &env_name)?;
            let args = if is_dir {
                vec![
                    "morloc".to_string(), "install".to_string(),
                    "--build".to_string(), src.clone(),
                ]
            } else {
                vec![
                    "morloc".to_string(), "make".to_string(),
                    "--install".to_string(), src.clone(),
                ]
            };
            let installed_before = installed_program_names(&cfg::env_data_dir(scope, &env_name));
            runner::run_in_env(
                Some((env_name.clone(), scope, ec)),
                runner::RunRequest {
                    verbose,
                    shell: false,
                    args,
                    user_env: Vec::new(),
                    engine_args: engine_arg,
                    flagfile,
                    phase: Phase::Run,
                    slurm_bridge: false,
                },
            )?;
            report_newly_installed(
                &installed_before,
                &installed_program_names(&cfg::env_data_dir(scope, &env_name)),
            );

            // 4. The build hook (`mim sync --installed`) snapshotted the program's
            //    Python locals into the environment and stored its resolved spec.
            //    Re-solve so the manager's world (lock, image, cache marker) carries
            //    them too; the pre-build solve above held them back.
            if has_py_locals {
                rematerialize_env(
                    &adopted_env_lock(&cfg::env_data_dir(scope, &env_name))?,
                    scope, &env_name, &[], keep_version, &[], verbose,
                )?;
            }
            Ok(())
        }

        // ---- view ----
        // Bare `mim view` shows the views. The word promises a look at something,
        // and the other `view` in this toolchain (`morloc-nexus view`) has
        // already taught that reading, so the two agree rather than compete.
        Cmd::View { action: None, env } => {
            let (env_name, scope, _ec) = resolve_env_or_default(env)?;
            let views = cfg::read_views(scope, &env_name)?;
            print_views(&env_name, &views, json);
            Ok(())
        }
        Cmd::View { action: Some(action), .. } => match action {
            ViewAction::Add { module, protocols, env } => {
                let (env_name, scope, ec) = resolve_env_or_default(env)?;
                require_env_writable(scope, &env_name, "`mim view add`")?;
                // A view shows an INSTALLED program; catch typos early.
                let launcher =
                    cfg::env_program_launcher(&ec, cfg::env_data_dir(scope, &env_name), &module);
                if !launcher.exists() {
                    return Err(ManagerError::EnvError(format!(
                        "Module '{module}' is not installed in environment '{env_name}' \
                         (no launcher at {}).\n  Install it first: mim install <src>.loc",
                        launcher.display()
                    )));
                }
                let mut views = cfg::read_views(scope, &env_name)?;
                views.add(&module, &protocols);
                cfg::write_views(scope, &env_name, &views)?;
                let protos: Vec<&str> = protocols.iter().map(|p| p.as_str()).collect();
                eprintln!(
                    "'{module}' is now in the {} view of '{env_name}'. Run 'mim start' to serve \
                     (--force if it is already serving).",
                    protos.join(" and ")
                );
                Ok(())
            }
            ViewAction::Rm { module, env } => {
                let (env_name, scope, _ec) = resolve_env_or_default(env)?;
                require_env_writable(scope, &env_name, "`mim view rm`")?;
                let mut views = cfg::read_views(scope, &env_name)?;
                if views.remove(&module) {
                    cfg::write_views(scope, &env_name, &views)?;
                    eprintln!("Removed '{module}' from the views of '{env_name}'. \
                               Run 'mim start' to apply (--force if it is already serving).");
                } else {
                    eprintln!("'{module}' was not in any view of '{env_name}'.");
                }
                Ok(())
            }
            ViewAction::List { env } => {
                let (env_name, scope, _ec) = resolve_env_or_default(env)?;
                let views = cfg::read_views(scope, &env_name)?;
                print_views(&env_name, &views, json);
                Ok(())
            }
            ViewAction::Eval { allow, off, env } => {
                let (env_name, scope, _ec) = resolve_env_or_default(env)?;
                require_env_writable(scope, &env_name, "`mim view eval`")?;
                let mut views = cfg::read_views(scope, &env_name)?;
                if off {
                    views.eval = None;
                    eprintln!("Disabled eval in '{env_name}'.");
                } else if allow.is_empty() {
                    views.eval = Some(EvalCapability { allow: Vec::new() });
                    eprintln!(
                        "Enabled eval in '{env_name}' with an EMPTY allow-list \
                         (eval can import nothing; add modules with --allow)."
                    );
                } else {
                    for m in &allow {
                        validate_allow_module(m)?;
                    }
                    views.eval = Some(EvalCapability { allow: allow.clone() });
                    eprintln!("Enabled eval in '{env_name}', allow-list: {}.", allow.join(", "));
                }
                cfg::write_views(scope, &env_name, &views)?;
                Ok(())
            }
        },

        // ---- env ----
        Cmd::Env { action } => match action {
            EnvAction::Prefix { env, lang } => {
                let (env_name, scope, _ec) = resolve_env_or_default(env)?;
                // The install prefix is host-relative: <env data dir>/modules.
                // Natively this is where the pools search directly; in a
                // container it is the host side of the mounted state volume.
                let modules = cfg::env_data_dir(scope, &env_name).join("modules");
                let path = match lang.as_deref() {
                    None | Some("cpp") | Some("c++") => modules,
                    Some("r") | Some("R") => modules.join("R"),
                    Some("py") | Some("python") => modules.join("python"),
                    Some(other) => {
                        return Err(ManagerError::EnvError(format!(
                            "unknown --lang '{other}' (expected cpp, r, or py)"
                        )));
                    }
                };
                println!("{}", path.display());
                Ok(())
            }
        },
        Cmd::Status => {
            let mut all_containers: Vec<serve::ServeContainerInfo> = Vec::new();
            for engine in [
                ContainerEngine::Podman,
                ContainerEngine::Docker,
                ContainerEngine::Apptainer,
            ] {
                if container::engine_installed(engine) {
                    if let Ok(containers) = serve::query_serve_containers(engine, verbose) {
                        all_containers.extend(containers);
                    }
                }
            }
            // Enrich each running container with its runtime serve-record
            // (mode / modules / url) -- authoritative even under host-networking
            // where `docker ps` shows no port.
            for c in all_containers.iter_mut() {
                let rt = cfg::find_env_scope(&c.env)
                    .ok()
                    .and_then(|scope| cfg::read_serve_runtime(scope, &c.env));
                if let Some(rt) = rt {
                    c.mode = rt.mode();
                    c.modules = rt.modules_summary();
                    c.url = if rt.token_required { format!("{} (token)", rt.url()) } else { rt.url() };
                }
            }
            // Serves found through their records: native ones (host processes),
            // and container ones named after someone else -- a system
            // environment served by root.
            for found in recorded_running_serves() {
                if !all_containers.iter().any(|c| c.name == found.name) {
                    all_containers.push(found);
                }
            }
            if json {
                #[derive(serde::Serialize)]
                struct StatusOutput { containers: Vec<serve::ServeContainerInfo> }
                let output = StatusOutput { containers: all_containers };
                println!("{}", serde_json::to_string_pretty(&output).unwrap());
            } else if all_containers.is_empty() {
                println!("No servers running.{}", sudo_hint());
            } else {
                println!("Running servers:");
                println!("  {:<16} {:<12} {:<20} {:<32} STATUS", "ENV", "MODE", "MODULES", "URL");
                for c in &all_containers {
                    println!(
                        "  {:<16} {:<12} {:<20} {:<32} {}",
                        c.env, c.mode, c.modules, c.url, c.status
                    );
                }
            }
            Ok(())
        }

        // ---- doctor ----
        Cmd::Doctor { env, system, deep, strict, slurm } => {
            let (env_name, env_scope, ec) = if let Some(ref n) = env {
                let s = if system { Scope::System } else { cfg::find_env_scope(n)? };
                let c = cfg::read_env_config(s, n)?;
                (n.clone(), s, c)
            } else {
                resolve_env_or_default(None)?
            };
            if ec.backend.is_native() {
                if slurm {
                    eprintln!("Note: --slurm applies to the container backend; ignoring for a native env.");
                }
                return doctor::native_doctor(verbose, &env_name, env_scope, &ec, deep, strict, json);
            }
            doctor::doctor(ec.engine()?, verbose, &env_name, env_scope, &ec, deep, strict, slurm, json)
        }

        // ---- demos (fetch curated examples) ----
        Cmd::Demos { list, tag, morloc_version, force } => {
            demos::run(list, tag, morloc_version, force)
        }

        // ---- clean (ENV-12) ----
        Cmd::Clean { name, system, crates, uninstalled, dry_run } => {
            clean_env(verbose, name, system, crates, uninstalled, dry_run)
        }

        // ---- in-environment dependency agent (hidden; run inside an env) ----
        Cmd::Sync { name, spec, root, installed } => {
            envagent::sync(&name, &spec, root.as_deref(), installed)?;
            Ok(())
        }
        Cmd::Spec => {
            envagent::spec()?;
            Ok(())
        }

    }
}

// ======================================================================
// Serve container discovery
// ======================================================================

// ======================================================================
// Native backend: materialize + new
// ======================================================================

/// Parse one `-x` engine flag: any flag but `--platform`, which the environment's
/// architecture owns (see `cfg::reject_platform_flag`). Rejecting at parse time
/// covers every command that takes `-x` without each remembering to check.
fn engine_arg_value(s: &str) -> std::result::Result<String, String> {
    cfg::reject_platform_flag(std::slice::from_ref(&s.to_string()))
        .map(|()| s.to_string())
        .map_err(|e| e.to_string())
}

// ======================================================================
// Dev environments: provision tooling around a source tree
//
// mim builds the image (base + baked ghcup/stack/cargo toolchain) and
// materializes the pixi env. It does NOT build the morloc compiler or runtime: an
// in-development source may legally not compile, so the developer builds them in
// the dev shell, where the toolchain and the working directory are available.
// ======================================================================

// ======================================================================
// Probing and stopping a recorded serve
// ======================================================================

// ======================================================================
// Tests
// ======================================================================

#[cfg(test)]
mod golden_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::write_default;
    use crate::test_fixtures::add_env;
    
    
    
    
    
    
    
    
    
    use crate::creating;
    use crate::environment;
    use crate::arch;
    
    
    
    
    
    
    
    
    
    
    
    
    
    
    
    
    
    
    
    
    
    use crate::types::CONTAINER_BASE_IMAGE;
    use std::fs;

    use clap::Parser;

    
    use crate::test_fixtures::{running_as_root, ScopeFixture};

    fn hint(args: &[&str]) -> Option<String> {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        run_separator_hint(&args)
    }

    /// A `run` whose command has options of its own is told where its `--`
    /// goes: after mim's options, before the command.
    #[test]
    fn the_run_hint_puts_the_separator_before_the_command() {
        assert_eq!(hint(&["mim", "run", "ls", "-l"]).as_deref(), Some("mim run -- ls -l"));
        assert_eq!(hint(&["mim", "-v", "run", "ls", "-l"]).as_deref(), Some("mim -v run -- ls -l"));
        assert_eq!(hint(&["mim", "run", "--env", "foo", "ls", "-l"]).as_deref(), Some("mim run --env foo -- ls -l"));
        assert_eq!(hint(&["mim", "run", "--env=foo", "ls", "-l"]).as_deref(), Some("mim run --env=foo -- ls -l"));
        assert_eq!(hint(&["mim", "run", "-x", "--gpus=all", "ls", "-l"]).as_deref(), Some("mim run -x --gpus=all -- ls -l"));
        assert_eq!(hint(&["mim", "run", "--slurm-bridge", "ls", "-l"]).as_deref(), Some("mim run --slurm-bridge -- ls -l"));
        assert_eq!(hint(&["mim", "run", "--bogus", "ls"]), None, "a mistyped option is not a missing separator");
        assert_eq!(hint(&["mim", "new", "run", "-l"]), None);
        assert_eq!(hint(&["mim", "run", "--env", "foo"]), None);
    }

    /// RUN-3: mim exits with a failed command's own status, printing nothing
    /// over its output, and never exits 0 for a failure.
    #[test]
    fn a_failed_command_exits_with_its_own_status() {
        assert_eq!(exit_status(&ManagerError::ChildExited(3)), 3);
        assert_eq!(exit_status(&ManagerError::ChildExited(130)), 130);
        assert_eq!(error_text(&ManagerError::ChildExited(3), false), None);
        assert_eq!(error_text(&ManagerError::ChildExited(3), true), None);
        for code in [0, 256, -1] {
            assert_eq!(exit_status(&ManagerError::ChildExited(code)), 1, "{code}");
        }
        let engine = ManagerError::EngineError { engine: ContainerEngine::Podman, code: 125, stderr: String::new() };
        assert_eq!(exit_status(&engine), 125);
        assert_eq!(exit_status(&ManagerError::NoCommand), 1);
        assert_eq!(
            error_text(&ManagerError::NoTerminal, false).as_deref(),
            Some("Error: an interactive shell requires a terminal (TTY).\nIf connecting over SSH, use: ssh -t <host> mim shell")
        );
        assert_eq!(exit_status(&ManagerError::NoTerminal), 1);
    }

    // ---- CLI shape: --env selector, --env-var rename, shell, no select ----

    #[test]
    fn run_takes_env_and_env_var_flags() {
        let cli = Cli::try_parse_from([
            "mim", "run", "--env", "dev", "--env-var", "FOO=bar", "--", "echo", "hi",
        ])
        .expect("run should parse --env and --env-var");
        match cli.command {
            Some(Cmd::Run { env, env_vars, command, .. }) => {
                assert_eq!(env.as_deref(), Some("dev"));
                assert_eq!(env_vars, vec!["FOO=bar".to_string()]);
                assert_eq!(command, vec!["echo".to_string(), "hi".to_string()]);
            }
            _ => panic!("expected Cmd::Run"),
        }
    }

    #[test]
    fn run_rejects_removed_shell_flag() {
        // --shell moved to the `shell` subcommand; run must no longer accept it.
        assert!(Cli::try_parse_from(["mim", "run", "--shell"]).is_err());
    }

    #[test]
    fn run_rejects_short_e_env_var() {
        // The old `-e/--env` passthrough is renamed to --env-var (no short form),
        // freeing --env for the environment selector.
        assert!(Cli::try_parse_from(["mim", "run", "-e", "FOO=bar", "--", "x"]).is_err());
    }

    #[test]
    fn shell_subcommand_parses() {
        let cli = Cli::try_parse_from(["mim", "shell", "--env", "dev"])
            .expect("shell should parse");
        assert!(matches!(cli.command, Some(Cmd::Shell { env: Some(ref e), .. }) if e == "dev"));
    }

    #[test]
    fn select_subcommand_removed() {
        assert!(Cli::try_parse_from(["mim", "select", "foo"]).is_err());
    }

    #[test]
    fn update_takes_version_and_reinit() {
        let cli = Cli::try_parse_from([
            "mim", "update", "--env", "e", "--morloc-version", "0.98.0",
        ])
        .expect("update should parse --morloc-version");
        match cli.command {
            Some(Cmd::Update { env, morloc_version, latest, reinit, ignore_module_compat, engine_arg }) => {
                assert_eq!(env.as_deref(), Some("e"));
                assert_eq!(morloc_version.as_deref(), Some("0.98.0"));
                assert!(!latest);
                assert!(!reinit);
                assert!(!ignore_module_compat);
                assert!(engine_arg.is_empty());
            }
            _ => panic!("expected Cmd::Update"),
        }
        // --reinit and --latest parse together; --force is gone.
        let cli = Cli::try_parse_from(["mim", "update", "--env", "e", "--reinit", "--latest"])
            .expect("update --reinit --latest should parse");
        assert!(matches!(cli.command, Some(Cmd::Update { latest: true, reinit: true, .. })));
        assert!(Cli::try_parse_from(["mim", "update", "--env", "e", "--force"]).is_err());
        // --ignore-module-compat parses.
        let cli = Cli::try_parse_from(
            ["mim", "update", "--env", "e", "--ignore-module-compat"],
        )
        .expect("update --ignore-module-compat should parse");
        assert!(matches!(
            cli.command,
            Some(Cmd::Update { ignore_module_compat: true, .. })
        ));
    }

    #[test]
    fn update_and_new_take_one_shot_build_flags() {
        let cli = Cli::try_parse_from([
            "mim", "update", "--env", "e", "-x", "--no-cache", "--engine-arg", "--pull",
        ])
        .expect("update -x should parse");
        match cli.command {
            Some(Cmd::Update { engine_arg, .. }) => {
                assert_eq!(engine_arg, vec!["--no-cache", "--pull"]);
            }
            _ => panic!("expected Cmd::Update"),
        }
        let cli = Cli::try_parse_from(["mim", "new", "e", "-x", "--no-cache"])
            .expect("new -x should parse");
        match cli.command {
            Some(Cmd::New { engine_arg, .. }) => {
                assert_eq!(engine_arg, vec!["--no-cache"]);
            }
            _ => panic!("expected Cmd::New"),
        }
    }

    #[test]
    fn every_engine_launcher_takes_a_one_shot_flagfile() {
        // run/shell/install/start launch an engine; each can swap the persisted
        // flag file for one invocation without touching it.
        for argv in [
            vec!["mim", "run", "--flagfile", "alt.yaml", "--", "true"],
            vec!["mim", "shell", "--flagfile", "alt.yaml"],
            vec!["mim", "install", "--flagfile", "alt.yaml", "main.loc"],
            vec!["mim", "start", "--flagfile", "alt.yaml"],
        ] {
            let cli = Cli::try_parse_from(&argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            let flagfile = match cli.command {
                Some(Cmd::Run { flagfile, .. })
                | Some(Cmd::Shell { flagfile, .. })
                | Some(Cmd::Install { flagfile, .. })
                | Some(Cmd::Start { flagfile, .. }) => flagfile,
                _ => panic!("{argv:?}"),
            };
            assert_eq!(flagfile.as_deref(), Some("alt.yaml"), "{argv:?}");
        }
    }

    #[test]
    fn new_and_modify_persist_a_flagfile_and_modify_can_clear_it() {
        let cli = Cli::try_parse_from(["mim", "new", "e", "--flagfile", "f.yaml"]).unwrap();
        assert!(matches!(cli.command, Some(Cmd::New { flagfile: Some(ref f), .. }) if f == "f.yaml"));
        let cli = Cli::try_parse_from(["mim", "modify", "--env", "e", "--flagfile", "f.yaml"]).unwrap();
        assert!(matches!(cli.command, Some(Cmd::Modify { flagfile: Some(ref f), no_flagfile: false, .. }) if f == "f.yaml"));
        let cli = Cli::try_parse_from(["mim", "modify", "--env", "e", "--no-flagfile"]).unwrap();
        assert!(matches!(cli.command, Some(Cmd::Modify { flagfile: None, no_flagfile: true, .. })));
        // Setting and clearing in one command is a contradiction.
        assert!(Cli::try_parse_from(["mim", "modify", "--env", "e", "--flagfile", "f", "--no-flagfile"]).is_err());
    }

    #[test]
    fn update_latest_conflicts_with_morloc_version() {
        // --latest and --morloc-version are mutually exclusive.
        assert!(Cli::try_parse_from([
            "mim", "update", "--env", "e", "--latest", "--morloc-version", "0.98.0",
        ]).is_err());
    }

    #[test]
    fn update_no_longer_takes_set_default() {
        // set-default moved to `modify`.
        assert!(Cli::try_parse_from(["mim", "update", "--env", "e", "--set-default"]).is_err());
    }

    #[test]
    fn new_and_modify_parse_shm_size() {
        let cli = Cli::try_parse_from(["mim", "new", "--shm-size", "4g"]).expect("new --shm-size");
        assert!(matches!(cli.command, Some(Cmd::New { shm_size: Some(ref s), .. }) if s == "4g"));
        let cli = Cli::try_parse_from(["mim", "new"]).unwrap();
        assert!(matches!(cli.command, Some(Cmd::New { shm_size: None, .. })));

        let cli = Cli::try_parse_from(["mim", "modify", "--env", "e", "--shm-size", "4g"])
            .expect("modify --shm-size");
        assert!(matches!(
            cli.command,
            Some(Cmd::Modify { shm_size: Some(ref s), no_shm_size: false, .. }) if s == "4g"
        ));
        let cli = Cli::try_parse_from(["mim", "modify", "--env", "e", "--no-shm-size"])
            .expect("modify --no-shm-size");
        assert!(matches!(cli.command, Some(Cmd::Modify { shm_size: None, no_shm_size: true, .. })));
        // Set and reset are exclusive.
        assert!(Cli::try_parse_from([
            "mim", "modify", "--env", "e", "--shm-size", "4g", "--no-shm-size"
        ])
        .is_err());
    }

    #[test]
    fn new_rejects_a_malformed_shm_size_before_any_side_effect() {
        let cmd = match Cli::try_parse_from(["mim", "new", "--shm-size", "2x"]).unwrap().command {
            Some(c) => c,
            None => unreachable!(),
        };
        let err = dispatch(false, false, cmd).unwrap_err().to_string();
        assert!(err.contains("--shm-size"), "got: {err}");
        assert!(err.contains("2x"), "got: {err}");
    }

    #[test]
    fn modify_set_default_is_local_unless_system_flag() {
        // A personal (local) default: no --system.
        let cli = Cli::try_parse_from(["mim", "modify", "--env", "shared", "--set-default"])
            .expect("modify --set-default should parse");
        assert!(matches!(cli.command, Some(Cmd::Modify { set_default: true, system: false, .. })));
        // The machine-wide default: --system.
        let cli = Cli::try_parse_from(["mim", "modify", "--env", "shared", "--set-default", "--system"])
            .expect("modify --set-default --system should parse");
        assert!(matches!(cli.command, Some(Cmd::Modify { set_default: true, system: true, .. })));
    }

    #[test]
    fn modify_parses_package_file_flags_and_dotfiles() {
        let cli = Cli::try_parse_from([
            "mim", "modify", "--env", "e",
            "--system-packages-file", "tools.apt",
            "--conda-packages-file", "tools.conda",
            "--dotfiles", "/tmp/d",
        ])
        .expect("modify should parse package-file flags and dotfiles");
        match cli.command {
            Some(Cmd::Modify { system_packages_file, conda_packages_file, dotfiles, .. }) => {
                assert_eq!(system_packages_file.as_deref(), Some("tools.apt"));
                assert_eq!(conda_packages_file.as_deref(), Some("tools.conda"));
                assert_eq!(dotfiles.as_deref(), Some("/tmp/d"));
            }
            _ => panic!("expected Cmd::Modify"),
        }
    }

    #[test]
    fn modify_parses_every_negation() {
        let cli = Cli::try_parse_from([
            "mim", "modify", "--env", "e",
            "--no-lang",
            "--no-system-packages-file",
            "--no-conda-packages-file",
            "--no-modules-file", "extra.txt",
            "--no-dotfiles",
            "--no-mount-home",
            "--no-cert-bundle",
        ])
        .expect("modify should parse the negations");
        match cli.command {
            Some(Cmd::Modify {
                no_lang,
                no_system_packages_file,
                no_conda_packages_file,
                no_modules_file,
                no_dotfiles,
                no_mount_home,
                no_cert_bundle,
                ..
            }) => {
                assert!(no_lang);
                assert!(no_system_packages_file);
                assert!(no_conda_packages_file);
                assert_eq!(no_modules_file, vec!["extra.txt".to_string()]);
                assert!(no_dotfiles);
                assert!(no_mount_home);
                assert!(no_cert_bundle);
            }
            _ => panic!("expected Cmd::Modify"),
        }
    }

    #[test]
    fn modify_unset_default_parses_and_takes_system() {
        let cli = Cli::try_parse_from(["mim", "modify", "--env", "e", "--unset-default"])
            .expect("modify --unset-default should parse");
        assert!(matches!(
            cli.command,
            Some(Cmd::Modify { unset_default: true, system: false, .. })
        ));
        let cli =
            Cli::try_parse_from(["mim", "modify", "--env", "e", "--unset-default", "--system"])
                .expect("modify --unset-default --system should parse");
        assert!(matches!(
            cli.command,
            Some(Cmd::Modify { unset_default: true, system: true, .. })
        ));
    }

    #[test]
    fn modify_env_name_parses_alone_and_alongside_other_settings() {
        let cli = Cli::try_parse_from(["mim", "modify", "--env", "old", "--env-name", "new"])
            .expect("modify --env-name should parse");
        match cli.command {
            Some(Cmd::Modify { env, env_name, .. }) => {
                assert_eq!(env.as_deref(), Some("old"));
                assert_eq!(env_name.as_deref(), Some("new"));
            }
            _ => panic!("expected Cmd::Modify"),
        }
        // A rename combines with a default change: the rename runs first and
        // the default is then set on the new name.
        let cli = Cli::try_parse_from([
            "mim", "modify", "--env", "old", "--env-name", "new", "--set-default",
        ])
        .expect("modify --env-name --set-default should parse");
        assert!(matches!(
            cli.command,
            Some(Cmd::Modify { env_name: Some(_), set_default: true, .. })
        ));
    }

    #[test]
    fn modify_rejects_a_flag_and_its_negation_together() {
        // Asking to both set and clear a setting is a contradiction, caught at
        // parse time rather than resolved by argument order.
        let contradictions: Vec<Vec<&str>> = vec![
            vec!["--lang", "py", "--no-lang"],
            vec!["--system-packages-file", "a.apt", "--no-system-packages-file"],
            vec!["--conda-packages-file", "a.conda", "--no-conda-packages-file"],
            vec!["--dotfiles", "/tmp/d", "--no-dotfiles"],
            vec!["--mount-home", "/tmp/h", "--no-mount-home"],
            vec!["--cert-bundle", "/tmp/ca.pem", "--no-cert-bundle"],
            vec!["--set-default", "--unset-default"],
        ];
        for args in contradictions {
            let mut argv = vec!["mim", "modify", "--env", "e"];
            argv.extend(args.iter().copied());
            assert!(
                Cli::try_parse_from(&argv).is_err(),
                "should reject: {}",
                args.join(" ")
            );
        }
    }

    #[test]
    fn modify_no_modules_file_is_repeatable() {
        let cli = Cli::try_parse_from([
            "mim", "modify", "--env", "e",
            "--no-modules-file", "a.txt",
            "--no-modules-file", "b.txt",
        ])
        .expect("--no-modules-file should repeat");
        match cli.command {
            Some(Cmd::Modify { no_modules_file, .. }) => {
                assert_eq!(no_modules_file, vec!["a.txt".to_string(), "b.txt".to_string()]);
            }
            _ => panic!("expected Cmd::Modify"),
        }
    }

    #[test]
    fn setup_subcommand_removed() {
        assert!(Cli::try_parse_from(["mim", "setup", "--engine", "podman"]).is_err());
    }

    // The `modify` guards below fire before any environment/filesystem access,
    // so they can be exercised straight through `dispatch`.
    #[derive(Default)]
    struct ModifyFlags {
        env_name: Option<String>,
        set_default: bool,
        unset_default: bool,
        system: bool,
        dotfiles: Option<String>,
        no_dotfiles: bool,
        no_lang: bool,
        no_system_packages_file: bool,
        no_conda_packages_file: bool,
        no_mount_home: bool,
        no_cert_bundle: bool,
        no_modules_file: Vec<String>,
        no_shm_size: bool,
    }

    fn modify_cmd(f: ModifyFlags) -> Cmd {
        Cmd::Modify {
            env: Some("e".to_string()),
            env_name: f.env_name,
            lang: Vec::new(),
            no_lang: f.no_lang,
            system_packages_file: None,
            no_system_packages_file: f.no_system_packages_file,
            conda_packages_file: None,
            no_conda_packages_file: f.no_conda_packages_file,
            modules_file: Vec::new(),
            no_modules_file: f.no_modules_file,
            dotfiles: f.dotfiles,
            no_dotfiles: f.no_dotfiles,
            mount_home: None,
            no_mount_home: f.no_mount_home,
            cert_bundle: None,
            no_cert_bundle: f.no_cert_bundle,
            base: None,
            shm_size: None,
            no_shm_size: f.no_shm_size,
            flagfile: None,
            no_flagfile: false,
            set_default: f.set_default,
            unset_default: f.unset_default,
            system: f.system,
        }
    }

    #[test]
    fn modify_system_requires_a_default_flag() {
        let err = dispatch(
            false,
            false,
            modify_cmd(ModifyFlags { system: true, ..Default::default() }),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("--system applies only to --set-default / --unset-default"),
            "got: {err}"
        );
        // --system is legal with either direction; both get past this guard and
        // fail later on the (nonexistent) environment instead.
        for f in [
            ModifyFlags { system: true, set_default: true, ..Default::default() },
            ModifyFlags { system: true, unset_default: true, ..Default::default() },
        ] {
            let err = dispatch(false, false, modify_cmd(f)).unwrap_err();
            assert!(
                !err.to_string().contains("--system applies only"),
                "--system should be accepted alongside a default flag; got: {err}"
            );
        }
    }

    #[test]
    fn modify_requires_at_least_one_change() {
        let err = dispatch(false, false, modify_cmd(ModifyFlags::default())).unwrap_err();
        assert!(err.to_string().contains("nothing to modify"), "got: {err}");
    }

    #[test]
    fn modify_env_name_counts_as_a_change() {
        let f = ModifyFlags { env_name: Some("renamed".to_string()), ..Default::default() };
        let err = dispatch(false, false, modify_cmd(f)).unwrap_err();
        assert!(
            !err.to_string().contains("nothing to modify"),
            "--env-name alone should be a change; got: {err}"
        );
    }

    #[test]
    fn modify_negations_each_count_as_a_change() {
        // Every `--no-` form must satisfy the "nothing to modify" guard on its
        // own, or the flag is unreachable without pairing it with another edit.
        let cases: Vec<(&str, ModifyFlags)> = vec![
            ("--no-lang", ModifyFlags { no_lang: true, ..Default::default() }),
            (
                "--no-system-packages-file",
                ModifyFlags { no_system_packages_file: true, ..Default::default() },
            ),
            (
                "--no-conda-packages-file",
                ModifyFlags { no_conda_packages_file: true, ..Default::default() },
            ),
            ("--no-dotfiles", ModifyFlags { no_dotfiles: true, ..Default::default() }),
            ("--no-mount-home", ModifyFlags { no_mount_home: true, ..Default::default() }),
            ("--no-cert-bundle", ModifyFlags { no_cert_bundle: true, ..Default::default() }),
            ("--no-shm-size", ModifyFlags { no_shm_size: true, ..Default::default() }),
            (
                "--no-modules-file",
                ModifyFlags {
                    no_modules_file: vec!["stdlib.txt".to_string()],
                    ..Default::default()
                },
            ),
            ("--unset-default", ModifyFlags { unset_default: true, ..Default::default() }),
        ];
        for (flag, f) in cases {
            let err = dispatch(false, false, modify_cmd(f)).unwrap_err();
            assert!(
                !err.to_string().contains("nothing to modify"),
                "{flag} alone should be a change; got: {err}"
            );
        }
    }

    #[test]
    fn new_parses_package_file_flags() {
        let cli = Cli::try_parse_from([
            "mim", "new", "e",
            "--conda-packages-file", "tools.conda",
            "--system-packages-file", "tools.apt",
        ])
        .expect("new should accept package-file flags");
        match cli.command {
            Some(Cmd::New { conda_packages_file, system_packages_file, .. }) => {
                assert_eq!(conda_packages_file.as_deref(), Some("tools.conda"));
                assert_eq!(system_packages_file.as_deref(), Some("tools.apt"));
            }
            _ => panic!("expected Cmd::New"),
        }
    }

    #[test]
    fn eval_takes_expr_and_optional_env() {
        let cli = Cli::try_parse_from(["mim", "eval", "--env", "e", "add 1 2"])
            .expect("eval should parse expr with --env");
        match cli.command {
            Some(Cmd::Eval { expr, env, .. }) => {
                assert_eq!(expr, "add 1 2");
                assert_eq!(env.as_deref(), Some("e"));
            }
            _ => panic!("expected Cmd::Eval"),
        }
    }

    #[test]
    fn eval_expr_allows_leading_hyphen() {
        let cli = Cli::try_parse_from(["mim", "eval", "-1"])
            .expect("eval should accept an expression starting with '-'");
        assert!(matches!(cli.command, Some(Cmd::Eval { ref expr, .. }) if expr == "-1"));
    }

    // ---- MCP config emission ----

    // ---- Type tests ----

    // ---- Error message tests ----

    // ---- Config default tests ----

    // ---- Config JSON round-trip tests ----

    #[test]
    fn new_takes_an_arch_in_every_ecosystem_spelling() {
        for (spelling, want) in [
            ("x86_64", arch::Arch::X86_64),
            ("amd64", arch::Arch::X86_64),
            ("arm64", arch::Arch::Arm64),
            ("aarch64", arch::Arch::Arm64),
        ] {
            let cli = Cli::try_parse_from(["mim", "new", "e", "--arch", spelling])
                .unwrap_or_else(|e| panic!("--arch {spelling} should parse: {e}"));
            match cli.command {
                Some(Cmd::New { arch, .. }) => assert_eq!(arch, Some(want), "{spelling}"),
                _ => panic!("expected Cmd::New"),
            }
        }
        // No image is published for it, so it is not a choice.
        assert!(Cli::try_parse_from(["mim", "new", "e", "--arch", "riscv64"]).is_err());
        // The OCI os/arch pair is docker's spelling, not this option's.
        assert!(Cli::try_parse_from(["mim", "new", "e", "--arch", "linux/amd64"]).is_err());
    }

    #[test]
    fn a_raw_platform_flag_is_refused_everywhere_it_could_enter() {
        // One-shot -x flags on every command that takes them, in either spelling
        // (each -x carries one token, so the bare form is `-x --platform -x <p>`).
        for cmd in ["new", "run", "shell", "update", "start", "install"] {
            for flag in ["--platform=linux/amd64", "--platform"] {
                let argv = ["mim", cmd, "-x", flag];
                let err = match Cli::try_parse_from(argv) {
                    Err(e) => e.to_string(),
                    Ok(_) => panic!("{argv:?} should be refused"),
                };
                assert!(err.contains("--arch"), "{argv:?}: {err}");
            }
        }
        assert!(Cli::try_parse_from(["mim", "run", "-x", "--no-cache", "--", "true"]).is_ok());
        // Every section of a flag file, for any engine.
        let tmp = tempfile::tempdir().unwrap();
        for (section, engine) in [("build", "docker"), ("run", "all"), ("start", "podman")] {
            let path = tmp.path().join(format!("{section}-{engine}.yaml"));
            std::fs::write(&path, format!("{section}:\n  {engine}:\n    - --platform=linux/amd64\n"))
                .unwrap();
            let err = cfg::read_flag_file(&path).unwrap_err().to_string();
            assert!(err.contains("--arch"), "{section}/{engine}: {err}");
        }
        let ok = tmp.path().join("ok.yaml");
        std::fs::write(&ok, "build:\n  docker:\n    - --no-cache\n").unwrap();
        assert!(cfg::read_flag_file(&ok).is_ok());
    }

    // ---- Container CLI argument tests ----



    // ---- --mount-home ----

    // ---- native Runner seam ----

    // ---- --lang pins ----

    #[test]
    fn new_parses_set_default_flag() {
        let cli = Cli::try_parse_from(["mim", "new", "foo", "--set-default"])
            .expect("new --set-default should parse");
        assert!(matches!(cli.command, Some(Cmd::New { set_default: true, .. })));
        // Absent by default.
        let cli = Cli::try_parse_from(["mim", "new", "foo"])
            .expect("new should parse");
        assert!(matches!(cli.command, Some(Cmd::New { set_default: false, .. })));
    }

    #[test]
    fn new_defaults_to_no_prompting() {
        let cli = Cli::try_parse_from(["mim", "new"]).expect("bare new should parse");
        assert!(matches!(cli.command, Some(Cmd::New { wizard: false, .. })));
    }

    #[test]
    fn new_parses_wizard_flag() {
        let cli = Cli::try_parse_from(["mim", "new", "--wizard"])
            .expect("new --wizard should parse");
        assert!(matches!(cli.command, Some(Cmd::New { wizard: true, .. })));
    }

    #[test]
    fn new_still_accepts_non_interactive() {
        // Scripts written against the old default keep working; the flag now
        // only restates what happens anyway.
        let cli = Cli::try_parse_from(["mim", "new", "foo", "--non-interactive"])
            .expect("new --non-interactive should still parse");
        assert!(matches!(cli.command, Some(Cmd::New { wizard: false, .. })));
    }

    #[test]
    fn new_rejects_wizard_with_contradictory_flags() {
        // Asking to be prompted and asking not to be is a contradiction, not a
        // precedence puzzle to resolve silently.
        assert!(Cli::try_parse_from(["mim", "new", "--wizard", "--non-interactive"]).is_err());
        // The local-runtime build is flag-only: it was never offered by the
        // prompts, so combining the two would silently ignore --wizard.
        assert!(Cli::try_parse_from(["mim", "new", "--wizard", "--local-runtime", "/rt"]).is_err());
    }

    #[test]
    fn new_parses_dev_flag() {
        let cli = Cli::try_parse_from(["mim", "new", "mydev", "--dev", "/src/morloc"])
            .expect("new --dev should parse");
        assert!(matches!(cli.command, Some(Cmd::New { dev: Some(ref p), .. }) if p == "/src/morloc"));
        // Absent by default.
        let cli = Cli::try_parse_from(["mim", "new", "foo"]).unwrap();
        assert!(matches!(cli.command, Some(Cmd::New { dev: None, .. })));
    }

    #[test]
    fn new_parses_local_runtime_flag() {
        let cli = Cli::try_parse_from(["mim", "new", "lr", "--local-runtime", "/rt"])
            .expect("new --local-runtime should parse");
        assert!(matches!(cli.command, Some(Cmd::New { local_runtime: Some(ref p), .. }) if p == "/rt"));
        let cli = Cli::try_parse_from(["mim", "new", "foo"]).unwrap();
        assert!(matches!(cli.command, Some(Cmd::New { local_runtime: None, .. })));
    }

    #[test]
    fn local_runtime_conflicts_with_version_and_dev() {
        // --local-runtime is mutually exclusive with both --morloc-version and --dev.
        assert!(Cli::try_parse_from([
            "mim", "new", "e", "--local-runtime", "/rt", "--morloc-version", "0.98.0",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "mim", "new", "e", "--local-runtime", "/rt", "--dev", "/src",
        ])
        .is_err());
    }

    fn dispatch_args(args: &[&str]) -> Result<()> {
        let cli = Cli::try_parse_from(args).unwrap();
        dispatch(false, false, cli.command.unwrap())
    }

    /// A `modify` the caller cannot finish is refused before it changes
    /// anything: clearing the machine-wide default needs root, so the rename asked for
    /// with it does not happen either.
    #[test]
    fn modify_refuses_clearing_the_system_default_before_renaming() {
        if running_as_root() {
            return;
        }
        let f = ScopeFixture::new(false);
        // F16: a system default names an environment by name, local first.
        crate::test_fixtures::write_default(Scope::System, Some("l"));
        f.chmod_system(0o555);
        crate::test_fixtures::add_env(Scope::Local, "l");
        let err = dispatch_args(&["mim", "modify", "--env", "l", "--env-name", "m", "--unset-default", "--system"])
            .unwrap_err();
        assert!(matches!(err, ManagerError::ConfigPermissionDenied(_)), "{err}");
        assert!(cfg::env_config_dir(Scope::Local, "l").exists(), "the environment was renamed");
        assert!(!cfg::env_config_dir(Scope::Local, "m").exists());
    }

    /// A dev environment needs docker or podman; asked for one on another
    /// engine, `new` refuses before it writes anything.
    #[test]
    fn a_dev_environment_on_apptainer_is_refused_before_anything_is_written() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        let src = tempfile::tempdir().unwrap();
        let src = src.path().to_string_lossy().to_string();
        let err = dispatch_args(&["mim", "new", "d", "--dev", &src, "--engine", "apptainer"]).unwrap_err();
        assert!(err.to_string().contains("--dev requires a docker or podman backend"), "{err}");
        assert!(!cfg::config_path(Scope::Local).exists(), "the default config was written");
        assert!(!cfg::env_config_dir(Scope::Local, "d").exists());
    }

    /// A setting the engine cannot carry is refused before `new` writes
    /// anything, not after it has begun creating the environment.
    #[test]
    fn a_setting_apptainer_cannot_carry_is_refused_before_anything_is_written() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        let home = tempfile::tempdir().unwrap();
        let home = home.path().to_string_lossy().to_string();
        let err = dispatch_args(&["mim", "new", "a", "--engine", "apptainer", "--mount-home", &home]).unwrap_err();
        assert!(err.to_string().contains("--mount-home applies only to docker/podman"), "{err}");
        assert!(!cfg::config_path(Scope::Local).exists(), "the default config was written");
        assert!(!cfg::env_config_dir(Scope::Local, "a").exists());
    }

    /// Every command that changes an environment refuses a system one the
    /// caller cannot write, before any side effect.
    #[test]
    fn changing_a_system_environment_without_write_access_is_refused() {
        if running_as_root() {
            return;
        }
        let f = ScopeFixture::new(true);
        let snap = f.tmp.path().join("pins.txt");
        fs::write(&snap, "foo abc123\n").unwrap();
        let snap = snap.to_string_lossy().to_string();
        let cases: Vec<Vec<&str>> = vec![
            vec!["mim", "install", "--env", "sys", "x.loc"],
            vec!["mim", "modify", "--env", "sys", "--modules-file", &snap],
            vec!["mim", "modify", "--env", "sys", "--shm-size", "4g"],
            vec!["mim", "view", "eval", "--env", "sys", "--off"],
            vec!["mim", "view", "rm", "--env", "sys", "foo"],
            vec!["mim", "start", "--env", "sys"],
            vec!["mim", "stop", "--env", "sys"],
        ];
        for args in cases {
            let err = dispatch_args(&args).unwrap_err().to_string();
            assert!(err.contains("system environment") && err.contains("requires root"),
                "{args:?}: {err}");
        }
        assert!(!cfg::env_data_dir(Scope::System, "sys").join("snapshots").exists());
    }

    /// ENV-9: installing into an environment with no recorded version must not
    /// provision it at the latest release; it fails before any side effect.
    #[test]
    fn install_into_a_version_less_environment_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        cfg::test_roots::set(tmp.path());
        let ec = EnvironmentConfig::new_backend(
            "nov".to_string(),
            Backend::Container(ContainerEngine::Podman),
            CONTAINER_BASE_IMAGE.to_string(),
            None,
            None,
            Vec::new(),
            Vec::new(),
        );
        cfg::write_env_config(Scope::Local, "nov", &ec).unwrap();
        fs::create_dir_all(cfg::env_data_dir(Scope::Local, "nov")).unwrap();
        let err = dispatch_args(&["mim", "install", "--env", "nov", "x.loc"])
            .unwrap_err()
            .to_string();
        assert!(err.contains("no usable morloc version"), "{err}");
    }

    /// SERVE-3: a serve record whose container is gone is removed by `stop`,
    /// not kept failing forever.
    #[test]
    fn stop_clears_a_record_whose_container_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        cfg::test_roots::set(tmp.path());
        let ec = EnvironmentConfig::new_backend(
            "gone".to_string(),
            Backend::Container(ContainerEngine::Podman),
            CONTAINER_BASE_IMAGE.to_string(),
            None,
            Some(Version::new(0, 98, 1)),
            Vec::new(),
            Vec::new(),
        );
        cfg::write_env_config(Scope::Local, "gone", &ec).unwrap();
        fs::create_dir_all(cfg::env_data_dir(Scope::Local, "gone")).unwrap();
        let record = ServeRuntime {
            mcp: vec!["m".to_string()],
            api: Vec::new(),
            eval: false,
            host: "127.0.0.1".to_string(),
            port: 9000,
            token_required: false,
            handle: Some(ServeHandle::Container {
                engine: ContainerEngine::Podman,
                name: "morloc-serve-test-no-such-container".to_string(),
            }),
        };
        cfg::write_serve_runtime(Scope::Local, "gone", &record).unwrap();
        dispatch_args(&["mim", "stop", "--env", "gone"]).unwrap();
        assert!(cfg::read_serve_runtime(Scope::Local, "gone").is_none());
    }

    /// SERVE-3: a record mim cannot verify makes `stop` refuse, naming the
    /// pid and group, and keep the record; `start` refuses too, and nothing
    /// is signalled. `--forget` drops the record, still signalling nothing.
    #[test]
    fn stop_refuses_an_unverifiable_server_until_forgotten() {
        use std::os::unix::process::CommandExt;
        let tmp = tempfile::tempdir().unwrap();
        cfg::test_roots::set(tmp.path());
        let ec = EnvironmentConfig::new_backend(
            "n".to_string(), Backend::Native, String::new(), None,
            Some(Version::new(0, 98, 1)), Vec::new(), Vec::new(),
        );
        cfg::write_env_config(Scope::Local, "n", &ec).unwrap();
        fs::create_dir_all(cfg::env_data_dir(Scope::Local, "n")).unwrap();
        let mut foreign = std::process::Command::new("sleep");
        foreign.arg("60").process_group(0);
        let mut child = foreign.spawn().unwrap();
        let pid = child.id();
        let record = ServeRuntime {
            mcp: Vec::new(),
            api: vec!["m".to_string()],
            eval: false,
            host: "127.0.0.1".to_string(),
            port: 9000,
            token_required: false,
            handle: Some(ServeHandle::Native { pid, pgid: pid, start: None, boot: None }),
        };
        cfg::write_serve_runtime(Scope::Local, "n", &record).unwrap();
        let err = dispatch_args(&["mim", "stop", "--env", "n"]).unwrap_err().to_string();
        let kept = cfg::read_serve_runtime(Scope::Local, "n").is_some();
        let start_err = dispatch_args(&["mim", "start", "--env", "n"]).unwrap_err().to_string();
        let alive_after_stop = child.try_wait().unwrap().is_none();
        dispatch_args(&["mim", "stop", "--env", "n", "--forget"]).unwrap();
        let forgotten = cfg::read_serve_runtime(Scope::Local, "n").is_none();
        let alive_after_forget = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        let _ = child.wait();
        assert!(err.contains(&format!("pid {pid}")) && err.contains("--forget"), "{err}");
        assert!(start_err.contains("cannot tell") && start_err.contains("--forget"), "{start_err}");
        assert!(kept, "a refused stop dropped the record");
        assert!(alive_after_stop && alive_after_forget, "an unverifiable server was signalled");
        assert!(forgotten, "--forget kept the record");
    }

    /// `-p` takes one port or one mapping, once: a second `-p` was dropped
    /// without a word.
    #[test]
    fn start_takes_a_bare_port_or_a_mapping_once() {
        let port = |args: &[&str]| match Cli::try_parse_from(args).map(|c| c.command) {
            Ok(Some(Cmd::Start { port, .. })) => Ok(port),
            Ok(_) => panic!("expected start"),
            Err(e) => Err(e),
        };
        assert_eq!(port(&["mim", "start", "-p", "8080"]).unwrap(), Some((8080, 8080)));
        assert_eq!(port(&["mim", "start", "-p", "9090:8080"]).unwrap(), Some((9090, 8080)));
        assert_eq!(port(&["mim", "start"]).unwrap(), None);
        assert!(port(&["mim", "start", "-p", "1", "-p", "2"]).is_err());
        assert!(port(&["mim", "start", "-p", "x"]).is_err());
        let cli = Cli::try_parse_from(["mim", "start", "--advertise-host", "box.lan"]).unwrap();
        assert!(matches!(cli.command,
            Some(Cmd::Start { advertise_host: Some(ref h), .. }) if h == "box.lan"));
    }



    /// ENV-5: `nuke` of the personal scope keeps a personal default that
    /// names a system environment.
    #[test]
    fn nuke_keeps_a_default_that_names_another_scope() {
        let _f = ScopeFixture::new(false);
        add_env(Scope::Local, "mine");
        write_default(Scope::Local, Some("sys"));
        dispatch_args(&["mim", "nuke", "--yes"]).unwrap();
        assert!(cfg::list_env_names(Scope::Local).is_empty());
        assert_eq!(environment::effective_default(), Some(("sys".to_string(), Scope::System)));
        let local = cfg::read_config::<Config>(&cfg::config_path(Scope::Local)).unwrap();
        assert_eq!(local.default_env.as_deref(), Some("sys"));
    }

    /// `doctor --system` names a scope for `--env`, so it is refused without one.
    #[test]
    fn doctor_system_requires_env() {
        assert!(Cli::try_parse_from(["mim", "doctor", "--system"]).is_err());
        assert!(Cli::try_parse_from(["mim", "doctor", "--system", "--env", "e"]).is_ok());
    }

    /// `--json` is honored or refused, never ignored.
    #[test]
    fn json_is_refused_where_a_command_has_none() {
        let emits = |args: &[&str]| emits_json(&Cli::try_parse_from(args).unwrap().command.unwrap());
        for args in [
            &["mim", "--json", "ls"][..],
            &["mim", "--json", "info"],
            &["mim", "--json", "status"],
            &["mim", "--json", "doctor"],
            &["mim", "--json", "view"],
            &["mim", "--json", "view", "list"],
        ] {
            assert!(emits(args), "{args:?}");
        }
        for args in [
            &["mim", "--json", "freeze"][..],
            &["mim", "--json", "start"],
            &["mim", "--json", "eval", "1"],
            &["mim", "--json", "stop"],
            &["mim", "--json", "view", "eval", "--off"],
        ] {
            assert!(!emits(args), "{args:?}");
        }
    }

    /// A `mim ...` command as written in help or a hint, made parseable:
    /// placeholders (`<env>`, `{name}`) become a word, and a trailing comment,
    /// ellipsis or shell continuation is dropped. `None` for text that is not
    /// a command line (prose, alternatives).
    fn example_argv(text: &str) -> Option<Vec<String>> {
        let line = text.split(" #").next()?.trim().trim_end_matches('\\').trim();
        if line.contains('|') || line.contains("...") || line.contains('[') {
            return None;
        }
        // Shell words: quotes group, and are removed.
        let mut words: Vec<String> = Vec::new();
        let mut cur = String::new();
        let mut quote: Option<char> = None;
        for c in line.chars() {
            match (quote, c) {
                (Some(q), c) if c == q => quote = None,
                (Some(_), c) => cur.push(c),
                (None, '\'' | '"') => quote = Some(c),
                (None, c) if c.is_whitespace() => {
                    if !cur.is_empty() {
                        words.push(std::mem::take(&mut cur));
                    }
                }
                (None, c) => cur.push(c),
            }
        }
        if !cur.is_empty() {
            words.push(cur);
        }
        for w in &mut words {
            if (w.starts_with('<') && w.ends_with('>')) || (w.starts_with('{') && w.ends_with('}')) {
                *w = "x".to_string();
            }
        }
        // `mim {}` is a message naming some subcommand, not a command line.
        let names_a_command = words.get(1).is_some_and(|w| w != "x");
        (words.first().map(String::as_str) == Some("mim") && names_a_command).then_some(words)
    }

    fn after_help_examples(cmd: &clap::Command, out: &mut Vec<String>) {
        if let Some(h) = cmd.get_after_help() {
            for line in h.to_string().lines() {
                let t = line.trim();
                if let Some(ex) = t.strip_prefix("$ ").or(Some(t)).filter(|t| t.starts_with("mim ")) {
                    out.push(ex.to_string());
                }
            }
        }
        for sub in cmd.get_subcommands() {
            after_help_examples(sub, out);
        }
    }

    /// Every command the help shows and every `mim ...` a message tells the
    /// user to run must parse: an example naming a flag that does not exist
    /// fails the first time anyone follows it.
    #[test]
    fn every_documented_mim_command_parses() {
        let mut found: Vec<(String, String)> = Vec::new();
        let mut help = Vec::new();
        after_help_examples(&Cli::command(), &mut help);
        found.extend(help.into_iter().map(|h| ("help".to_string(), h)));
        for path in crate::testsupport::rust_sources() {
            let text = fs::read_to_string(&path).unwrap();
            for (i, piece) in text.split('`').enumerate() {
                if i % 2 == 1 && piece.starts_with("mim ") && !piece.contains('\n') {
                    found.push((crate::testsupport::src_relative(&path), piece.to_string()));
                }
            }
        }
        let mut bad = Vec::new();
        for (origin, ex) in &found {
            let Some(argv) = example_argv(ex) else { continue };
            if let Err(e) = Cli::try_parse_from(&argv) {
                // Prose names a command (`mim install`) without its arguments.
                use clap::error::ErrorKind;
                if !matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::MissingRequiredArgument) {
                    bad.push(format!("{origin}: `{ex}`: {}", e.kind()));
                }
            }
        }
        assert!(found.len() > 50, "found only {} examples", found.len());
        assert!(bad.is_empty(), "{} unparseable:\n{}", bad.len(), bad.join("\n"));
    }

    #[test]
    fn lang_accepts_comma_delimited_and_repeated() {
        // `--lang py,r,cpp` (one flag, comma-separated) must resolve to the same
        // pins as `--lang py --lang r --lang cpp`, and both forms may be mixed.
        let comma = Cli::try_parse_from(["mim", "new", "foo", "--lang", "py,r,cpp"])
            .expect("comma-separated --lang should parse");
        let repeated = Cli::try_parse_from([
            "mim", "new", "foo", "--lang", "py", "--lang", "r", "--lang", "cpp",
        ])
        .expect("repeated --lang should parse");
        let mixed = Cli::try_parse_from([
            "mim", "new", "foo", "--lang", "py@3.12,r", "--lang", "cpp",
        ])
        .expect("mixed --lang should parse");
        let lang_of = |cli: Cli| match cli.command {
            Some(Cmd::New { lang, .. }) => lang,
            _ => panic!("expected Cmd::New"),
        };
        let expect = vec![
            ("py".to_string(), None),
            ("r".to_string(), None),
            ("cpp".to_string(), None),
        ];
        assert_eq!(parse_lang_pins(&lang_of(comma)), expect);
        assert_eq!(parse_lang_pins(&lang_of(repeated)), expect);
        assert_eq!(
            parse_lang_pins(&lang_of(mixed)),
            vec![
                ("py".to_string(), Some("3.12".to_string())),
                ("r".to_string(), None),
                ("cpp".to_string(), None),
            ]
        );
    }

    /// ENV-2: a `new` that fails after writing into the data dir (the CA
    /// bundle here) removes everything; `ls` then lists nothing, and an
    /// unmarked remnant is removed by `rm`.
    #[test]
    fn a_failed_native_new_leaves_no_remnant() {
        let _serial = creating::tests::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = tempfile::tempdir().unwrap();
        cfg::test_roots::set(tmp.path());
        let bundle = tmp.path().join("ca.pem");
        fs::write(&bundle, morloc_deps::cert::public_roots_pem()).unwrap();
        let snapshots = SnapshotPlan {
            no_default: true,
            user_files: vec![
                ("s.txt".to_string(), "root a\n".to_string()),
                ("s.txt".to_string(), "root a\n".to_string()),
            ],
        };
        let err = native_new(
            Scope::Local, Some("e".to_string()), Vec::new(), Vec::new(), None, None,
            Some(bundle.to_string_lossy().into_owned()), true, false, false, &snapshots,
        );
        assert!(err.is_err());
        assert!(!cfg::env_data_dir(Scope::Local, "e").exists());
        assert!(!cfg::env_config_dir(Scope::Local, "e").exists());
        assert!(creating::list_remnants(Scope::Local).is_empty());

        fs::create_dir_all(cfg::env_data_dir(Scope::Local, "old").join("home")).unwrap();
        assert_eq!(creating::list_remnants(Scope::Local).len(), 1);
        dispatch_args(&["mim", "rm", "old"]).unwrap();
        assert!(!cfg::env_data_dir(Scope::Local, "old").exists());
    }
}
