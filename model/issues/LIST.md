# Issue List

Open problems only; a fixed entry is deleted, so numbers have gaps. Spec
items cite these as `Code: deviates F<n>`.

## Needs a ruling

### F145 Native launches leak the caller's ambient variables
RUN-5. Native serve (runner/native.rs native_serve) inherits the caller's
`_MORLOC_*`, so a serve started from inside env A carries A's hook and
store. Native `mim run -- morloc init` sets no `MORLOC_BIN_LINK=off` and
links into ~/.local/bin (PROV-5, see F96). Read, not reproduced.

### F146 `mim start --force` stops the running server before validating
SERVE-3. The start arm calls `clear_for_start` before `resolve_serve_spec`,
env-var collection, the auth refusal and port selection, so a start those
refuse has already stopped the old server (cli/mod.rs, Cmd::Start). Read,
not reproduced.

### F144 mim-only variables use the compiler's user prefix
IFC-11, compiler ENV-1. `MORLOC_MIM_ENV`, `MORLOC_REAL_ZDOTDIR`,
`MORLOC_RELEASE_TAG`, `MORLOC_LANG_SUPPORT`, `MORLOC_FHS_NIXPKGS` and
`MORLOC_DEMOS_BASE` are read only by mim, yet carry the `MORLOC_` prefix the
compiler reserves for its declared user settings; none is in env.tsv. Rename
to `MIM_*`, or declare them in the compiler's table? `MIM_ENV_NAME` and
`MORLOC_REAL_ZDOTDIR` are also spelled in shell templates and assets, outside
`morloc-deps::envvars`.

### F64 Bridge resources encode "unset" as a sentinel
`submit.resources` fields are required `i32`s, and the morloc runtime sends
-1 for a resource the label leaves out. The meaning of each value is spread
across two copies of the flag rules (`bridge.rs::resource_args`, runtime
`slurm_ffi.rs::sbatch_resource_args`), and a client that omits a field fails
to decode. Optional fields (absent = unset) would state it in the wire
format; that changes the bridge protocol, so it needs a ruling.

### F6 System-env `rm` leaves each user's `system-homes/<name>`
ENV-7. The private home lives in each user's own data dir
(`config::system_env_user_home`), which root's `rm` cannot reach. Sweep
lazily, or leave them as the user's files?

### F12 `abi_version` is parsed and never used
PROV-6 (open). `MorlocVersions::abi_version` and `version::ABI_VERSION`
are unused; doctor has no ABI check. "ABI" also names the interpreter-minor
pin in `deps/abi.rs`. The field is required by serde, so a manifest
that drops it (PROV-6 candidate c) is refused by this mim.

### F14 `_MORLOC_ENV` is the env name natively but `"container"` in OCI
RUN-2. Is it the environment's name or only a flag? The compiler tests only
non-emptiness. IFC-7 and the manual's variable list should then say
which (`serve::oci_managed_markers`).

### F16 A system default can resolve to a local environment
ENV-5 says a system default names a system environment, but defaults are
bare names resolved local-first, and
`the_displayed_default_is_the_one_commands_use` asserts that on purpose.
Also `new --system --set-default` writes the system default, `modify
--set-default` on a system env the caller's local one.

### F17 `view eval --allow` accepts modules that are not installed
SERVE-2. Entries are checked to be one module name, not to be installed.
Eval imports modules, which may be libraries with no launcher; what counts
as installed for the allow-list?

### F25 Flag-file entries run through `sh -c` on every read
`config.rs` interpolates each `env.flags.yaml` entry into `sh -c "printf
..."`, so `$(...)` runs on every mim command, for every user of a system
env; a shell failure silently falls back to whitespace splitting. Expand
entries at all?

### F26 System-dependency providers are handled inconsistently
`pixi.rs` makes every provider except exact `"host"` a conda dependency
(including `vcpkg`); `EnvSpec::native_blockers` lowercases and is used only
by the manager. What does each provider mean in a container? Since compiler
PKG-12 (2026-11-19) the compiler emits no `system` entries (C++ link names
were sent there and solved as conda packages), so only a hand-written
envspec reaches this path.

### F27 Undecided small behaviors
- Native `run` may download pixi (`provision_pixi`); may `run` use the
  network? (`locate_pixi` never downloads.)
- `demos` never matches a `-local` env version, so it always falls back to
  the latest release.

### F136 A native launch inherits the caller's `MORLOC_STATE`
Native launches set `MORLOC_HOME` but leave `MORLOC_STATE` alone. Run from
inside a container env (whose image bakes `MORLOC_STATE=/opt/morloc-state`),
a native env's builds and Rust cache go to the outer env's state. Does
DEP-13 intend that inheritance? Read.

## Needs design (model first)

### F3 Configuration-only changes are not serialized
ENV-8. The manager takes the environment lock (DEP-4) around its solves,
`rm`, rename, and `modify`'s rebuild from its snapshot through its
rollback. The rest of `new`/`update`/`modify` (config record, default,
dotfiles, home, shm, flag file, certificates) runs unlocked, so two such
commands on one environment interleave. Ruled 2026-11-04 for `modify`'s
rebuild; the configuration steps remain.

### F5 `update` and `modify` are not atomic
ENV-6. `update` has no rollback. `modify` rolls back only the rebuild;
earlier changes (rename, default, dotfiles, home, shm, flag file, pins,
certificates) stay.

### F24 Configuration read-modify-write is unlocked
ENV-8. Writes are locked and atomic, reads are not, so default, rename and
`modify` updates can be lost; `install_flag_file` copies non-atomically.
`modify` reads the record once, unlocked, and writes that copy back
(mount home, shm, the final write, the rollback): an `update` that ran
meanwhile loses its new `built_image` and `morloc_version`. The default's
read-modify-write in set/clear/rename runs outside the config file lock.

### F65 Crates are outside the environment's solve
DEP-3, DEP-7, DEP-8. Ruled 2026-10-14: crates join the one solved
environment. One cargo lock per environment, resolved over a workspace of
the runtime crates and every program's rust-deps; pools build against it
and the compiler's per-pool lock merge goes. A crate has one version per
semver-compatible line (cargo links several major lines into one binary,
and the ecosystem depends on it). Compiler side and evidence:
compiler model/runtime/issues/build-and-text.md.

## Other

### F8 Apptainer does not work end to end
ENV-4, SERVE-3/6/7. Apptainer stays a backend, as ENV-4 says (user,
2026-11-28); fixing it is its own work. Broken:
image build emits Docker argv and never sets `base_sif`/`layered_sif`;
the container probe answers Absent for an Apptainer serve; serve needs a `%startscript` mim never
writes, and gets no read-only root, `_MORLOC_IMMUTABLE` or shm size; `run`
exports no `_MORLOC_ENV`/`_MORLOC_BUILD_HOOK`/`_MORLOC_BIN`.
Also F130.

### F10 Unverified downloads
PROV-2. Checksummed: the compiler, the mim agent, the rust source and the
lang-support asset (refused when its published digest fails). Not verified:
the host pixi (`provision_pixi`), pixi in images (`curl pixi.sh/install.sh`),
`stdlib-snapshot.txt`, the demos tarball and manifest, ghcup in dev images.

### F15 A command's own exit 125 reads as an engine error
RUN-3. docker/podman use 125 for their own failures (apptainer 255), and a
command exiting with that status is indistinguishable
(`container_command_status`). Needs the engine's stderr or an in-container
wrapper.

### F18 A failed `--locked` install re-solves on any error
DEP-7. `pixi::install_locked` treats every non-zero exit (a network error
too) as a stale lock, and the fallback solve may move versions. Telling
them apart needs pixi's exact stale-lock message.

### F63 `start` picks a free port, then binds it later
`find_free_host_port` binds and releases; another process can take the port
before the server binds.

### F68 A concurrent rebuild can drop a first install's spec
DEP-3. `seed_installed_store` (main.rs) drops an installed spec whose
`exe/<name>` is absent. The hook records `installed/<name>` before the
compiler creates `exe/<name>` (after the pools compile), so a `mim update`
in that window drops the spec and solves its packages out of the prefix.
Read, not reproduced.

### F69 A build under another state is not superseded by an install
DEP-13. An install with Python locals supersedes scratch specs named exactly
`<name>`; a scratch build `<name>@<state>` from another state keeps its live
path, which meets the install's snapshot of the same package in one solve.
Read; how the renderer resolves two sources for one package is unchecked.

### F70 The hook can misjudge the build's state
DEP-13. The hook derives the compiler's state (`MORLOC_STATE`, else
`MORLOC_HOME`, else `$HOME/.local/share/morloc`) but not a `home:` from the
compiler's config file or `--config`, and resolves a relative
`MORLOC_STATE` against its own cwd (the staging build dir). Each error
records an own-state build as scratch. Fix: the compiler passes its resolved
state to the hook (an `interface.md` change).

### F71 flock across a VM bind mount is assumed
DEP-4. On macOS Docker Desktop and podman machine the store reaches the
container through a VM file share; whether flock there excludes the host's
lock is unverified.

### F72 A failed install leaves its Python snapshot behind
DEP-4. `vendor_py_locals` copies an install's Python locals into the pixi
project before the solve; a solve that fails leaves the copy, and only the
next successful install sweeps it. Disk only: nothing references it.

### F66 The native record is not refreshed by an in-env re-solve
RUN-1, RUN-6. The record `run`/`shell`/`doctor` replay is written only at
materialize (`materialize_native_env`). The in-env agent re-solves the
same prefix and re-captures into
`.morloc-activation.json` (`envstore::solve_world`), which the record never
reads, so a package that adds an activation (a new compiler, a rust
activation) reaches `morloc make` builds but not a later `shell`. Read, not
reproduced.

### F76 mim's own --lang spec can name a language IFC-2 does not list
IFC-2. The envspec mim writes for `--lang` pins may carry `futhark`; IFC-2
lists `py`, `r`, `cpp`, `rust`. The item or the writer changes. Read, not
reproduced.

### F78 morloc make with _MORLOC_ENV and no hook only warns for language-only programs
IFC-7. The compiler's `runSync` throws only when the program declares
package deps (`requireHook = declaresDeps`); a program with pools and no
deps builds with no provisioning. Compiler side. Read, not reproduced.

### F79 An install's store key is the build key, not the installed name
IFC-8, DEP-3. `morloc make --install main.loc` calls the hook with `--name
main` but installs under `exe/<module>`; two such installs share
`installed/main.json` and the second solve drops the first's packages until
the next manager solve reseeds by `exe/<name>`. Compiler side. Read, not
reproduced.

### F80 A lang-support table without schema_version is accepted
DEP-2. An absent `schema_version` reads as the current one
(`lang_schema_version` default, asserted by a test), so a table from a
compiler that predates the field is not refused. Ruling: refuse it, or say
in DEP-2 that absent means 1.0?

### F81 The manager's solve drops scratch builds' local Python packages
DEP-3. `gather_env_specs` strips every scratch spec's Python locals before a
manager solve, so `mim update`/`modify` uninstalls a scratch-built program's
local package. They are stripped because a container `/work` path is not a
host path. Read, not reproduced.

### F82 A conda-forge request merges into another channel
DEP-8, IFC-3. `merge_channel` lets any explicit channel beat an absent one,
but on the wire absent IS conda-forge; conda-forge `x` and bioconda `x` from
two programs solve to bioconda with no error. Read, not reproduced.

### F83 A conda package and a Python local or pypi package of one name are not compared
DEP-8. conda and pypi requirements merge in separate maps, so both reach
pixi with no conflict check. Read, not reproduced.

### F86 Serves and frozen images never run the hook under the immutable mark
DEP-10, IFC-3. The hook now refuses, before writing, a sync under
_MORLOC_IMMUTABLE that would solve or needs a binding rebuilt. But mim never
sets the mark together with the hook: serves and frozen images export no
_MORLOC_ENV/_MORLOC_BUILD_HOOK, so a `morloc make` there builds with no
provisioning instead of being refused. IFC-3's "editable honored only where
not immutable" is then moot: any new local is a world change and refused.
Once the hook does run there, a world whose solve record is gone and whose
manifest was rewritten by runtime adoption reads as changed and is refused.

### F87 No test compares the contract versions with the compiler's
Comments in `version.rs` and the compiler's `Version.hs` cite a conformance
test guarding the two sides' version constants; none exists.

### F93 Toolchain and package cache live outside the scope data roots
ENV-3. The docker/podman prefix is an engine volume
(`serve::prefix_volume`); the container package cache is one machine-wide
volume (`morloc-pixi-cache`); native solves use `~/.cache/rattler`. The
spec names these or the code moves them. Read, not reproduced.

### F94 doctor may fail healthy dev and prerelease environments
ENV-11. A fresh `new --dev` env has no `morloc init` output until the
developer builds the compiler, so `check_data_dirs` fails on the runtime dirs
and `exe` (is a dev env "healthy" before its first build?).
`check_staleness` compares a prerelease manifest version with `morloc
--version`, which may drop the suffix (unverified). The `/dev/shm` scan calls
a segment leaked when its pid is in another pid namespace. Container doctor
has no agent check. Read, not reproduced.

### F96 Runtime builds can write outside the environment
PROV-5. Apptainer exports MORLOC_BIN_LINK_DIR under the host home, which
the agent's `morloc init` honors; neither apptainer nor native init sets
CARGO_HOME, so cargo's registry may land in `~/.cargo` unless the rust
activation sets it. Read, not reproduced.

### F99 run does not always use the user's directory
RUN-1. Apptainer puts a host-wide link dir ahead of the env's programs on
PATH; a native run with a deleted cwd runs in the env data dir. Read, not
reproduced. Files that a rootless docker run with `--user` (mim before
RUN-1's ruling) wrote in the user's own directories stay subuid-owned; mim
reclaims only the env's data dir.

### F100 Apptainer runs keep foreign activations
RUN-4. Apptainer runs pass the host environment through (no `--cleanenv`),
so a host conda activation reaches in-container builds. See F101. Read, not
reproduced.

### F101 Apptainer forwards the whole host environment
RUN-5. `build_apptainer_args` and `serve_apptainer_instance` emit no
`--cleanenv`, so every host variable crosses into apptainer runs, shells and
serves, including the caller's `_MORLOC_*`, `MORLOC_RUNTIME_DIR`,
`MORLOC_MCP_TOKEN` and `MORLOC_EVAL_AUTH` (a build in env A can run env N's
hook). Also unclear: a one-shot `--flagfile` replaces the env's flag file.
Read, not reproduced.

### F104 The in-env solve's CONDA_SSL_VERIFY is scrubbed
Inside a native env the sandbox scrub strips CONDA_* (CONDA_SSL_VERIFY
included) and envstore passes no cert file. Likely no effect on pixi. Read,
not reproduced.

### F105 start --mcp serves a module no view names
SERVE-1. `resolve_serve_spec` turns `--mcp <program>` into a one-module
spec without reading views.yaml. Keep it as a stated exception or drop it.
Read, not reproduced.

### F106 The serve token is still stored by the engine
SERVE-4. mim now names the token on the engine's command line and values it
in the engine process's environment, but docker/podman keep it in the
container's stored config (`docker inspect`); avoiding that needs a secret
file the nexus reads, a compiler change, or a ruling that scopes "never
written to disk" to mim's own files. `--env-var`/`--env-file` values still
go on the engine's argv (the engine process's own environment is no place
for them), and `--auth-token` puts the token on mim's argv
(`MORLOC_MCP_TOKEN` in mim's environment is the argv-free form). Read.

### F110 The serve token reaches every pool and eval child
Nothing removes MORLOC_MCP_TOKEN after the nexus reads it, so any served
function can read it. Compiler side. Read, not reproduced.

### F114 Freeze writes the environment's home and mounts it read-write
FRZ-4. Before validating the programs, freeze creates the env home
(`ensure_env_home`) and runs them with the environment mounted read-write,
so a program's `--help` can write into it. It also takes no environment
lock, so a concurrent install can be captured half-written (see F3).

### F116 The slim cut keeps build-phase packages missing from its name list
FRZ-8. `prune::BUILD_ONLY_STEMS` is a fixed list and lang-support's `phase`
is ignored, so pip and setuptools stay in every slim Python image. The
linkage check skips the language bindings and "started" is `--help` only.
Read, not reproduced.

### F117 A loopback serve under a VM-backed engine on Linux is unreachable
`serve_plan` assumes `--network host` reaches the host loopback on Linux;
with Docker Desktop for Linux it binds the VM's. Read, low confidence.

### F118 Runtime entries provisioned before digest stamps are never compared
PROV-4. A `.provisioned` stamp holding only a version predates the asset
digests and is accepted as is, so a re-published release is detected only
for entries provisioned since. Read.

### F120 The legacy binding check misses R's minor and Python's ABI flags
For a compiler without `bindings_check` (IFC-10), `abi::shim_defects`
(morloc-deps/src/abi.rs) checks only that the R artifact exists, and
`python_shim_minor` drops the free-threaded `t` from the cpython tag, so a
cpython-313t binding passes against a regular 3.13. Compilers with the
check are judged by the compiler.

### F128 The SELinux relabel guard blocks only `/`, `/tmp`, `/var/tmp`
`selinux::is_unsafe_system_path`; `/etc`, `/usr`, `/var`, `/home` pass, and
`normalize` does not resolve `..`. `mim run` from `/etc` on an enforcing
host relabels it. Read.

### F130 `rm` of a serving Apptainer env never stops the instance
`container::probe` answers Absent for Apptainer, so `remove_engine_object`
returns without stopping and the data dir is deleted under it. See F8. Read.

### F133 `install` of a path outside the cwd fails in a container env
`mim install /abs/path` or `../x` passes the host path to `morloc envspec`
and `morloc make` inside the container, where only the cwd is mounted (at
/work). Read (cli/mod.rs install arm).

### F135 An Apptainer serve is not immutable
`serve_apptainer_instance` sets no `_MORLOC_IMMUTABLE`, no home mount, no
read-only root and no shm size, so a build in a served env may provision
into the live runtime. SERVE-6; part of F8. Read.

### F137 `doctor` on a system env can create the system data root
`config::dir_writable` creates a missing directory to probe it, and
native doctor calls it on `data_dir(Scope::System)`, so a doctor run with
write access creates `/usr/local/share/morloc`. A check must change
nothing. Read.

### F138 A symlinked home is relabelled under SELinux
RUN-1. The work dir is `current_dir()` (a physical path) but `HOME` is
compared raw (`runner/launch.rs` `work_mount_labels`, `selinux.rs`
`is_safe_to_relabel`, and `paths.rs` for `--mount-home`). With `/home` a
link to `/var/home` (Silverblue, CoreOS) a run or capture from home gets
`:z` on the whole home. RUN-1's text also names only run and shell, and
says an unsafe directory is mounted unlabelled where the code refuses all
but the home. Read.

### F139 A script-provisioned language is refused only after provisioning
`mim new --lang futhark` on apptainer (or native) writes config.json and
the creation marker and provisions the runtime before `requirements.rs`
refuses the language: which languages install by script is known only from
the runtime's lang-support table. With `--no-init` the refusal never runs.
Read.

### F150 A docker context is one store per name
SERVE-3. The recorded endpoint names a context, not where it points:
`docker context update` of the same name to another daemon reads as the
same store, so that daemon's "no such container" drops a live serve's
record. `DOCKER_HOST=<the default socket>` and the default context compare
unequal (unknown, safe). Read.

### F151 `rm` without a serve record deletes data under an unrecorded serve
SERVE-3, ENV-7. After `stop --forget`, or when a container of the env's
name runs that no record names, `rm` removes the environment's data and
volume under it; only an in-use image refusal may stop it. Read.

### F152 An apptainer serve is known by its instance name alone
SERVE-3. Apptainer instances carry no label, so `served` takes any
instance of the recorded name for the serve, though another may have taken
the name since: `stop` or `start --force` then stops that instance.
Read.

### F153 A port conflict at `start` is never explained
`container_run` inherits stderr, so `serve_environment`'s
`run_err` is empty and its "port is already in use" message never shows.
Read.

### F154 An env.yaml's name is not checked against its directory
ENV-1. `read_env_config` takes the `name:` an env.yaml holds without
comparing it with the directory it was found under, so `info` shows one
name for an environment commands know by another. Read.

### F157 Setting a default copies the system config into the user's
ENV-8. `set_default_environment`, when the local config cannot be read,
writes the system config as the user's own, which then hides every later
change to the system config; `clear_default_environment` overwrites an
unreadable config with defaults. Read.

### F158 `modify` writes certificates before its other steps can fail
ENV-6, F5. `cert::prepare_for_env` runs during validation, before rename,
dotfiles and the flag file; a later failure leaves new certificate files
under a record naming the old bundle. The certificate snapshot is restored
only when the rebuild fails. Read.

### F159 `modify`'s rollback keeps its home and shm changes, and hides failures
ENV-6, F5. The record snapshot for rollback is taken after mount-home and
shm are applied, so a rolled-back modify keeps them; every rollback step
discards its error, so a failed rollback reports only the first error and
leaves the env half-changed without saying so. Read.
