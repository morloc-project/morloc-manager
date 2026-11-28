# Running (RUN)

### RUN-1 A command runs with the environment's installation and the user's directory
Intent: ruled 2026-11-20
Code: deviates F66, F99, F138
Tests: the_container_user_is_the_caller_for_every_daemon_mapping, a_selinux_capture_from_home_disables_labels, a_selinux_capture_refuses_a_path_unsafe_to_relabel, docker_security_options_tell_rootless_from_userns_remap, every_container_run_goes_through_run_argv, a_selinux_run_from_home_disables_labels, a_bind_joins_read_only_and_relabel_options, reclaiming_files_chowns_them_to_the_host_caller, a_served_container_relabels_every_bind_mount_and_no_volume

`run` and `shell` execute with the environment's compiler, runtime,
toolchain and installed programs first on `PATH`, `MORLOC_HOME` set to its
runtime, and the user's current directory as the working directory (mounted
at `/work` in a container). Files written there belong to the invoking user.
Under rootless Docker the container runs as its root, which is the caller;
under rootful Docker with userns-remap it runs in the host user namespace.
A failed rootless probe is an error, never taken for rootful. Under
SELinux, a directory unsafe to relabel (the home directory) is mounted with
labelling disabled for that container. A server drops every capability and
cannot gain privileges. `start` and `rm` hand back to the caller files an
earlier docker run wrote as another uid.

### RUN-2 A managed command can build
Intent: proposed
Code: deviates F14

Every command mim launches in an environment exports `_MORLOC_ENV` (the
environment's name), `_MORLOC_BUILD_HOOK` (the agent, PROV-8),
`_MORLOC_BIN` (the compiler) and `_MORLOC_ENV_CONTRACT` (IFC-11), together, so `morloc make` inside it keeps the
toolchain in step (DEP-1).

### RUN-3 The exit status is the command's
Intent: proposed
Code: deviates F15
Tests: a_command_status_is_never_taken_for_an_engine_error, a_failed_command_exits_with_its_own_status, a_failed_native_command_is_an_error_carrying_its_status

mim exits with the status of the command it ran. A failure of mim or the
engine before the command starts is reported as such and never confused
with a status the command chose.

### RUN-4 Foreign activations never leak into an environment
Intent: proposed
Code: deviates F100

Before a solve, a build or a native command, mim removes the variables of
any conda, mamba or pixi environment active on the host, so two package
worlds never mix compiler flags or library paths.

### RUN-5 Only declared variables cross into a container
Intent: proposed
Code: deviates F101

A container sees the host's environment variables only as named with
`--env-var` or `--env-file`. Extra engine flags come from the environment's
flag file, by phase and engine, then the command line.

### RUN-6 The environment's toolchain does not depend on the caller's shell
Intent: ruled 2026-10-25
Code: deviates F66
Tests: toolchain_vars_are_pinned_to_the_prefix, captured_compiler_resolves_without_path, capture_activates_once_and_records_no_conda_bookkeeping, capture_fails_when_the_compiler_is_not_installed, a_doubled_activation_fails_the_capture, recorded_activation_drops_conda_bookkeeping, a_recorded_host_compiler_is_reported, only_override_forms_are_scrubbed_at_run_time, cc_rs_target_forms_are_tool_vars, a_recorded_bare_compiler_is_pinned_on_read, a_cached_bare_compiler_is_pinned_on_read, shell_warns_when_startup_files_drop_the_prefix_from_path, shell_warns_when_startup_files_switch_conda_prefix, shell_is_quiet_when_startup_files_keep_the_prefix

mim captures an activation once, from a shell holding none of the caller's
compiler, build-flag or package-search variables (the SDK selection stays
the caller's), and fails when the activation scripts ran twice or when
`$CC` or `$CXX` is not a program in the prefix. Every program variable
it records (compilers, binutils, cargo's target linker, the per-target
forms cc-rs reads first) names its tool by absolute path in the
environment's prefix, and a native command sees none of the caller's
per-target program or flag overrides (`TARGET_CC`, `CC_<target>`,
`CFLAGS_<target>`, cargo's target linker) that the record does not set. The record carries no `CONDA_SHLVL`
and no `CONDA_BACKUP_*`, so a conda in the user's shell activates on top of
the environment, ahead of it on `PATH`, rather than deactivating it. Native
`run` and `shell` export `_MORLOC_STRICT_CONDA`, so a `morloc init` there
holds its tools to the prefix. `shell` never undoes the user's startup
files; it warns when they moved `CONDA_PREFIX` or dropped the prefix's
`bin` from `PATH`, and when the record names a compiler that is not a
program in the prefix or came from a capture that ran the scripts twice;
`update` then captures again even when the requirements are unchanged.

### RUN-7 An interactive shell without a bashrc gets mim's default
Intent: proposed
Code: conforms 2026-11-27
Tests: a_shell_without_a_bashrc_runs_the_default, a_users_bashrc_replaces_the_default, the_default_bashrc_is_seeded_for_editing, an_edited_default_bashrc_is_used

A bash `shell` sources the system bash init, then the home's `~/.bashrc`
when it has one and mim's default startup file otherwise. The default
colors `ls` and `grep`, sets a short prompt behind the environment tag,
and prints a greeting naming the environment and its morloc version. The
user's copy of the default is `bashrc` in mim's config dir, written from
the built-in on first use and read on every launch.

### RUN-8 A native launch's variables are its own
Intent: ruled 2026-11-28
Code: conforms 2026-11-28
Tests: a_native_launch_takes_none_of_mims_variables_from_its_caller, a_native_serve_sees_its_environment_and_the_callers_overrides, native_run_launches_are_unchanged

A native launch sets `MORLOC_HOME` and `MORLOC_STATE` to the environment's
data dir, and sets or removes each variable mim manages (`MORLOC_BIN_LINK`,
`MORLOC_BIN_LINK_DIR` and every `_MORLOC_` variable); none of them is
taken from the caller. Only `-e` overrides them. A build under another
state (DEP-13) sets `MORLOC_STATE` after the launch.
