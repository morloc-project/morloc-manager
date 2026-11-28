//! The interactive `mim new` session: prompts, the review of the plan, and
//! the setup file that replays it.

use super::EngineArg;
use crate::cert;
use crate::container;
use crate::environment;
use crate::hostprobe;
use crate::layout;
use crate::prompt;
use crate::provision;
use crate::container::check_docker_socket;
use crate::environment::{
    check_system_write_access, default_env_name_for_version, resolve_new_env_name,
};
use crate::error::{ManagerError, Result};
use crate::inputs::read_package_file;
use crate::paths::{absolutize, expand_tilde};
use crate::runtime_source::resolve_dev_source;
use crate::types::{*};
use crate::refusal::{dev_is_local_scope_only, refuse, supports, supports_script_langs, Setting, Substrate};

/// The terminal width for wrapping echoed lists: `$COLUMNS` when a shell exports
/// it, else 80. Kept dependency-free (no terminal-size crate).
pub(crate) fn term_width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&w| w >= 20)
        .unwrap_or(80)
}

/// Print `items` to stderr in wrapped, left-aligned columns sized to the
/// terminal, for echoing a parsed list (e.g. a package file) back to the user.
fn eprintln_columns(items: &[String]) {
    if items.is_empty() {
        return;
    }
    let col_w = items.iter().map(|s| s.len()).max().unwrap_or(0) + 2;
    let cols = std::cmp::max(1, term_width().saturating_sub(2) / col_w);
    for row in items.chunks(cols) {
        let line: String = row.iter().map(|s| format!("{s:<col_w$}")).collect();
        eprintln!("  {}", line.trim_end());
    }
}

/// Prompt for an optional package-file path (interactive `new`); a blank line
/// yields an empty list, otherwise the answer is taken as a path -- the file is
/// read, parsed, and its contents echoed in columns as immediate feedback. A bad
/// path is reported and re-prompted rather than aborting the session.
fn prompt_package_file(label: &str) -> prompt::Result<Vec<String>> {
    let help = "path to a file with one package per line";
    let mut rejected: Option<String> = None;
    loop {
        // A retry re-offers the rejected text on the editable line. Re-prompting
        // blank would make the very next Enter mean "no packages", turning a
        // reported mistake into a silent skip; clearing the line stays a
        // deliberate act.
        let ans = match &rejected {
            Some(prev) => prompt::path_seeded(label, help, prev)?,
            None => prompt::path(label, help)?,
        };
        let ans = ans.trim().to_string();
        // Blank is the only skip: every other answer is a path, so a file really
        // named `none` is reachable.
        if ans.is_empty() {
            return Ok(Vec::new());
        }
        // Expand ~ like every other path prompt, so a hand-typed ~/pkgs.txt works.
        match read_package_file(&expand_tilde(&ans).to_string_lossy()) {
            Ok(list) if list.is_empty() => {
                eprintln!("  (file lists no packages)");
                return Ok(list);
            }
            Ok(list) => {
                eprintln!("  {} package(s):", list.len());
                eprintln_columns(&list);
                return Ok(list);
            }
            Err(e) => {
                eprintln!("  {e}");
                eprintln!("  Fix the path, or clear the line to skip.");
                rejected = Some(ans);
            }
        }
    }
}

/// Prompt for the morloc version to provision. Returns the requested spec:
/// `None` tracks the latest release (honoring $MORLOC_RELEASE_TAG); `Some(v)` is
/// a concrete version. A specific version is checked for a published release (the
/// tried URL is shown on failure); if it cannot be verified (not found, offline,
/// or GitHub unreachable) the user may re-enter, accept it anyway (provisioning
/// surfaces the real error later), or fall back to latest.
fn interactive_choose_version(current: Option<&str>, cert_bundle: Option<&str>) -> prompt::Result<Option<String>> {
    // Seed the default from the current value (when re-editing) so a bare Enter
    // keeps it; `None` (latest) shows "latest".
    let default = current.unwrap_or("latest");
    loop {
        let choice = prompt::text("morloc version", default)?;
        let choice = choice.trim().to_string();
        if choice.eq_ignore_ascii_case("latest") {
            return Ok(None);
        }
        // PROV-9: checked with the bundle the session was given.
        let pending = cert::pending_trust(cert_bundle)?;
        match provision::verify_release(&pending.trust, &choice) {
            Ok(tag) => {
                eprintln!("  Found release {tag}.");
                return Ok(Some(choice));
            }
            Err(e) => {
                eprintln!("  Could not verify a published morloc release for '{choice}':");
                eprintln!("  {e}");
                if prompt::confirm("Use it anyway?", false)? {
                    return Ok(Some(choice));
                }
                // Otherwise loop and re-prompt (enter 'latest' to fall back).
            }
        }
    }
}

/// The languages offerable in the wizard, in display order: the conda-provisioned
/// core (`py r cpp rust`) first, then script-provisioned languages (`futhark`),
/// which need a container image build and so are offered only on an OCI backend.
/// Derived from `layout` so the picker cannot drift from what the toolchain
/// supports.
fn language_shortnames(script_langs: bool) -> Vec<&'static str> {
    let mut shorts: Vec<&'static str> = layout::LANGUAGES.to_vec();
    if script_langs {
        shorts.extend(layout::SCRIPT_LANGUAGES);
    }
    shorts
}

/// Language multi-select. Returns the chosen short names (e.g. `["py","cpp"]`).
/// Selecting a language here PINS it: it is installed by default and kept in the
/// environment even when no morloc module uses it (a general toolchain to keep
/// around). Leaving the set empty is the norm -- any language a built module uses
/// is provisioned automatically on demand. On first entry nothing is pre-checked;
/// when re-editing, `current` (short names, possibly `lang@ver` from `--lang`)
/// pre-checks exactly that set.
fn interactive_choose_langs(script_langs: bool, current: &[String]) -> prompt::Result<Vec<String>> {
    let shorts = language_shortnames(script_langs);
    let labels: Vec<String> = shorts.iter().map(|s| s.to_string()).collect();
    // Defaults: the `current` selection when re-editing (matched by the short name
    // before any `@version`), else nothing -- the baseline is opt-in; unpinned
    // languages are added on demand at build time.
    let default: Vec<usize> = if current.is_empty() {
        Vec::new()
    } else {
        shorts
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                current
                    .iter()
                    .any(|c| c.split('@').next() == Some(**s))
            })
            .map(|(i, _)| i)
            .collect()
    };
    let chosen = prompt::multiselect(
        "Languages to keep installed (optional; others are added on demand)",
        labels,
        &default,
    )?;
    let chosen_shorts: Vec<&str> = chosen.into_iter().map(|i| shorts[i]).collect();
    Ok(merge_lang_pins(&chosen_shorts, current))
}

/// Reattach any `lang@version` pin carried in `current` to a chosen short name, so
/// re-editing the language set keeps a kept language's pin while a newly-added
/// language stays bare. Matches on the short name before the `@`.
fn merge_lang_pins(chosen_shorts: &[&str], current: &[String]) -> Vec<String> {
    chosen_shorts
        .iter()
        .map(|short| {
            current
                .iter()
                .find(|c| c.split('@').next() == Some(*short))
                .cloned()
                .unwrap_or_else(|| short.to_string())
        })
        .collect()
}

/// An entry in the interactive backend menu.
struct BackendOption {
    pub(crate) backend: Backend,
    pub(crate) label: &'static str,
    /// None when selectable; Some(reason) when listed but non-selectable.
    pub(crate) disabled: Option<String>,
}

/// Build the backend menu for this host: native (per host capability) plus each
/// container engine (per installed binary), in a fixed order so the default (the
/// first viable entry) is deterministic. Non-viable options are listed but
/// greyed and non-selectable, each with the reason it is unavailable.
fn backend_options(container_only: bool) -> Vec<BackendOption> {
    let profile = hostprobe::probe_host();
    // A dev env builds in a container, so native is offered only for release envs.
    let native_disabled = if container_only {
        Some("not available for a dev environment (dev builds in a container)".to_string())
    } else if profile.native_capable {
        None
    } else {
        Some(profile.reason)
    };
    let mut opts = vec![BackendOption {
        backend: Backend::Native,
        label: "native",
        disabled: native_disabled,
    }];
    // Container engines follow native, in the shared ContainerEngine::ALL order.
    for eng in ContainerEngine::ALL {
        // A dev env is docker/podman only; apptainer is listed but greyed for dev.
        let disabled = if container_only && !supports(Substrate::of_engine(eng), Setting::Dev) {
            Some("not available for a dev environment (docker/podman only)".to_string())
        } else if container::engine_installed(eng) {
            None
        } else {
            Some("not installed".to_string())
        };
        opts.push(BackendOption {
            backend: Backend::Container(eng),
            label: eng.name(),
            disabled,
        });
    }
    opts
}

/// Prompt for the execution backend from the host's viable options. The default
/// is the first selectable entry. Greyed (unsupported / not-installed) entries
/// are rejected with a re-prompt. Errors when nothing is viable. `container_only`
/// greys native (dev environments build in a container).
fn interactive_choose_backend(container_only: bool) -> prompt::Result<Backend> {
    let opts = backend_options(container_only);
    let default_ix = opts.iter().position(|o| o.disabled.is_none()).ok_or_else(|| {
        ManagerError::EnvError(
            "No usable backend on this host: the native backend is unavailable and no \
             container engine (podman/docker/apptainer) is installed. Install one \
             (e.g. Docker or Podman) and try again."
                .to_string(),
        )
    })?;
    // inquire has no native "disabled" rows, so unavailable engines keep their
    // reason inline and are re-prompted if picked.
    let labels: Vec<String> = opts
        .iter()
        .map(|o| match &o.disabled {
            None => o.label.to_string(),
            Some(reason) => format!("{}  (unavailable: {reason})", o.label),
        })
        .collect();
    loop {
        let ix = prompt::select_indexed("Runtime engine", labels.clone(), default_ix)?;
        if let Some(reason) = &opts[ix].disabled {
            eprintln!("  '{}' is not available ({reason}). Pick another.", opts[ix].label);
            continue;
        }
        let backend = opts[ix].backend;
        if backend == Backend::Container(ContainerEngine::Docker) {
            check_docker_socket(ContainerEngine::Docker);
        }
        return Ok(backend);
    }
}

/// Prompt for the environment scope. System scope is offered only when the
/// system config dir is writable (root / sufficient privileges); otherwise it is
/// shown greyed. Shown only for container backends (see `interactive_new_session`).
fn interactive_choose_scope() -> prompt::Result<Scope> {
    let system_writable = check_system_write_access().is_ok();
    let system_label = if system_writable {
        "system  (/etc/morloc)".to_string()
    } else {
        "system  (/etc/morloc, unavailable: requires root)".to_string()
    };
    let labels = vec!["local   (~/.config/morloc)".to_string(), system_label];
    loop {
        match prompt::select_indexed("Scope", labels.clone(), 0)? {
            0 => return Ok(Scope::Local),
            1 if system_writable => return Ok(Scope::System),
            _ => eprintln!("  System scope requires root. Re-run with sudo to use it."),
        }
    }
}

/// Prompt for an optional dotfiles directory to seed the environment's home. A
/// blank line means no dotfiles; every other answer is a path (with ~ expanded),
/// checked for existence and re-prompted on error. `current` (when re-editing)
/// is pre-filled so a bare Enter keeps it. Docker/podman only.
fn interactive_choose_dotfiles(current: Option<&str>) -> prompt::Result<Option<String>> {
    let msg = "Dotfiles directory (blank for none)";
    let help = "copied into the env home";
    // A rejected entry is re-offered on the editable line (see
    // `prompt_package_file`): re-prompting blank would let the next Enter turn a
    // reported mistake into a silent "none".
    let mut seed: Option<String> = current.map(str::to_string);
    loop {
        let choice = match &seed {
            Some(cur) => prompt::path_seeded(msg, help, cur)?,
            None => prompt::path(msg, help)?,
        };
        let choice = choice.trim().to_string();
        // Blank is the only skip: every other answer is a path, so a dotfiles
        // profile directory really named `none` is reachable.
        if choice.is_empty() {
            return Ok(None);
        }
        let expanded = expand_tilde(&choice);
        if expanded.is_dir() {
            let mut names: Vec<String> = match std::fs::read_dir(&expanded) {
                Ok(entries) => entries
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect(),
                Err(e) => {
                    eprintln!("  cannot read {}: {e}", expanded.display());
                    seed = Some(choice);
                    continue;
                }
            };
            names.sort();
            // Guardrails against the common footguns (an empty pick, or an
            // accidental $HOME / huge tree that would be copied wholesale).
            if names.is_empty() {
                eprintln!("  {} is empty; nothing would be copied. Choose another, or clear the line for none.", expanded.display());
                seed = Some(choice);
                continue;
            }
            // Canonicalize both sides so a symlinked / `..`-spelled home is caught.
            let canon = std::fs::canonicalize(&expanded).ok();
            let home_canon = dirs::home_dir().and_then(|h| std::fs::canonicalize(h).ok());
            if canon.is_some() && canon == home_canon {
                eprintln!("  Warning: that is your home directory; copying all of it is unusual.");
                if !prompt::confirm("Copy the entire home directory?", false)? {
                    seed = Some(choice);
                    continue;
                }
            } else if names.len() > 200 {
                eprintln!("  That directory has {} top-level entries.", names.len());
                if !prompt::confirm("Copy all of them into the env home?", false)? {
                    seed = Some(choice);
                    continue;
                }
            }
            // Echo the top-level entries (basenames) that will be copied in, in
            // the same column format used for package files.
            eprintln!("  These {} files will be copied into the env home:", names.len());
            eprintln_columns(&names);
            return Ok(Some(expanded.to_string_lossy().into_owned()));
        }
        if expanded.is_file() {
            eprintln!("  {choice} is a file, not a directory (this field takes the FOLDER holding your dotfiles).");
        } else {
            eprintln!("  No such directory: {choice}.");
        }
        eprintln!("  Fix the path, or clear the line to skip.");
        seed = Some(choice);
    }
}

/// Prompt for an optional host directory to bind-mount as the environment's
/// `$HOME`. A blank line means the env owns its home; every other answer is
/// taken as a path, so a directory really named `none` is reachable. The path
/// may not exist
/// yet (it is created when the plan is applied), so only its parent is checked
/// here; the full validation lives in `resolve_mount_home`. The answer is made
/// absolute before it is returned -- it is recorded in the setup file and later
/// resolved from a possibly different working directory, so a relative entry
/// (`z/`) must not stay relative. Docker/podman only.
fn interactive_choose_mount_home(current: Option<&str>) -> prompt::Result<Option<String>> {
    let msg = "Persistent home directory (blank for none)";
    let help = "host dir mounted as $HOME; survives `mim rm`; shared both ways";
    // A rejected entry is re-offered on the editable line (see
    // `prompt_package_file`), so a reported mistake cannot become a silent skip.
    let mut seed: Option<String> = current.map(str::to_string);
    loop {
        let choice = match &seed {
            Some(cur) => prompt::path_seeded(msg, help, cur)?,
            None => prompt::path(msg, help)?,
        };
        let choice = choice.trim().to_string();
        if choice.is_empty() {
            return Ok(None);
        }
        let expanded = absolutize(&expand_tilde(&choice));
        if expanded.is_dir() {
            return Ok(Some(expanded.to_string_lossy().into_owned()));
        }
        if expanded.exists() {
            eprintln!("  {choice} is a file, not a directory.");
        } else {
            match expanded.parent() {
                Some(parent) if parent.is_dir() => {
                    eprintln!("  {} does not exist yet; it will be created.", expanded.display());
                    return Ok(Some(expanded.to_string_lossy().into_owned()));
                }
                _ => eprintln!("  No such directory, and its parent does not exist: {choice}."),
            }
        }
        eprintln!("  Fix the path, or clear the line to skip.");
        seed = Some(choice);
    }
}

/// Prompt for the CA bundle to trust for this env's package fetches. A fresh
/// prompt gates on the "behind a corporate firewall?" question; when re-editing
/// an existing bundle (`current` set), the current path is pre-filled so a bare
/// Enter keeps it and erasing removes it -- inspecting the field never silently
/// clears a CLI-supplied `--cert-bundle`. The chosen bundle is validated inline
/// (a one-line result); the full per-certificate report is printed once when the
/// bundle is applied at build time.
fn interactive_choose_cert_bundle(current: Option<&str>) -> prompt::Result<Option<String>> {
    if current.is_none()
        && !prompt::confirm("Behind a corporate firewall (needs a custom CA bundle)?", false)?
    {
        return Ok(None);
    }
    // A rejected entry is re-offered on the editable line (see
    // `prompt_package_file`), so a reported mistake cannot become a silent skip.
    let mut seed: Option<String> = current.map(str::to_string);
    loop {
        let choice = match &seed {
            Some(cur) => prompt::path_seeded(
                "CA bundle path (PEM/DER; blank to remove)",
                "trusted for package fetches",
                cur,
            )?,
            None => prompt::path("CA bundle path (PEM/DER)", "trusted for package fetches; blank to skip")?,
        };
        let choice = choice.trim().to_string();
        if choice.is_empty() {
            return Ok(None);
        }
        let expanded = expand_tilde(&choice);
        if expanded.is_dir() {
            eprintln!("  {choice} is a directory, not a file (expected a PEM/DER bundle).");
            eprintln!("  Fix the path, or clear the line to skip.");
            seed = Some(choice);
            continue;
        }
        match cert::quick_check(&expanded) {
            Ok(n) => {
                eprintln!("  CA bundle OK ({n} certificate{}).", if n == 1 { "" } else { "s" });
                return Ok(Some(expanded.to_string_lossy().into_owned()));
            }
            Err(e) => {
                eprintln!("  {e}");
                eprintln!("  Fix the path, or clear the line to skip.");
                seed = Some(choice);
            }
        }
    }
}

/// Prompt for an optional dev-mode source tree. A "no" answer means a normal
/// release env; a path is validated as a morloc source tree and re-prompted on
/// error. Returns the absolute source path when dev is chosen.
fn interactive_choose_dev() -> prompt::Result<Option<String>> {
    if !prompt::confirm("Development mode (build morloc from a source tree)?", false)? {
        return Ok(None);
    }
    loop {
        let choice = prompt::path("morloc source path", "the repo to build the compiler + runtime from")?;
        let choice = choice.trim();
        if choice.is_empty() {
            return Ok(None);
        }
        // resolve_dev_source validates the tree (stack.yaml, binders/*, ...).
        match resolve_dev_source(choice) {
            Ok(abs) => {
                eprintln!("  Valid morloc source tree: {}", abs.display());
                return Ok(Some(abs.to_string_lossy().into_owned()));
            }
            Err(e) => eprintln!("  {e}. Enter a morloc source path, or leave blank."),
        }
    }
}

/// Prompt for the environment name, defaulting to `dev` for a dev env (a host
/// typically has just one) or the version-derived name otherwise. On an invalid
/// name or a collision with an existing environment, report it and let the user
/// enter a different name or cancel (blank). Returns `None` on cancel.
fn interactive_choose_name(
    scope: Scope,
    requested_version: Option<&str>,
    is_dev: bool,
) -> prompt::Result<Option<String>> {
    let default_name = if is_dev {
        "dev".to_string()
    } else {
        default_env_name_for_version(requested_version)
    };
    // First ask with the default pre-filled on an editable line.
    let mut candidate = prompt::text_editable("Environment name", &default_name)?;
    loop {
        match resolve_new_env_name(scope, Some(candidate.clone()), requested_version) {
            Ok(name) => return Ok(Some(name)),
            Err(e) => eprintln!("  {e}"),
        }
        // Re-ask; a blank answer now cancels rather than re-selecting the default.
        let next = prompt::text("Enter a different name (blank to cancel)", "")?;
        let next = next.trim().to_string();
        if next.is_empty() {
            return Ok(None);
        }
        candidate = next;
    }
}

/// Prompt for whether to tag the new environment as the default. Defaults to
/// yes when no default exists yet, otherwise no (and names the current default,
/// which choosing yes would replace).
fn interactive_choose_set_default(current_default: Option<&str>) -> prompt::Result<bool> {
    match current_default {
        None => prompt::confirm("Make this the default environment?", true),
        Some(cur) => {
            eprintln!("  The current default environment is '{cur}'; choosing yes replaces it.");
            prompt::confirm("Make this the default environment?", false)
        }
    }
}

/// A fully-resolved `new` request, produced by the interactive session and
/// dispatched to the native or container builder.
pub(super) struct NewPlan {
    pub(crate) scope: Scope,
    pub(crate) backend: Backend,
    pub(crate) name: String,
    /// `None` tracks the latest release; `Some(v)` pins a concrete version. For a
    /// dev env this is the stdlib/library base version.
    pub(crate) requested_version: Option<String>,
    pub(crate) lang: Vec<String>,
    pub(crate) system_packages: Vec<String>,
    pub(crate) conda_packages: Vec<String>,
    pub(crate) dotfiles: Option<String>,
    /// `Some(path)` bind-mounts that host directory as the env's `$HOME`
    /// (docker/podman only). Mutually exclusive with `dotfiles`.
    pub(crate) mount_home: Option<String>,
    pub(crate) make_default: bool,
    /// `Some(path)` builds a DEV env from that morloc source tree (container-only,
    /// local scope). `None` for a normal release env.
    pub(crate) dev_source: Option<String>,
    /// `--cert-bundle` / firewall-prompt path to a corporate CA bundle to trust.
    pub(crate) cert_bundle: Option<String>,
}

/// The `new` command's inputs, threaded into the interactive session. Each
/// `cli_*` field, when set, fixes its dimension and skips the matching prompt.
pub(crate) struct NewSessionInput {
    pub(crate) name: Option<String>,
    pub(crate) cli_version: Option<String>,
    pub(crate) cli_engine: Option<EngineArg>,
    pub(crate) cli_lang: Vec<String>,
    pub(crate) cli_system_package: Vec<String>,
    pub(crate) cli_conda_package: Vec<String>,
    pub(crate) cli_system: bool,
    pub(crate) cli_dotfiles: Option<String>,
    pub(crate) cli_mount_home: Option<String>,
    pub(crate) cli_set_default: bool,
    pub(crate) cli_dev: Option<String>,
    pub(crate) cli_cert_bundle: Option<String>,
}

/// A setting shown (and editable) in the confirmation summary. Only the fields
/// applicable to the chosen backend appear.
#[derive(Clone, Copy)]
enum EditField {
    Dev,
    Name,
    Version,
    Scope,
    Langs,
    Cert,
    Packages,
    CondaPackages,
    Dotfiles,
    MountHome,
    Default,
}

impl EditField {
    pub(super) fn label(self, plan: &NewPlan) -> &'static str {
        match self {
            EditField::Dev => "dev source",
            EditField::Name => "name",
            // For a dev env the version is the stdlib base, not the compiler.
            EditField::Version => if plan.dev_source.is_some() { "stdlib base" } else { "version" },
            EditField::Scope => "scope",
            EditField::Langs => "languages",
            EditField::Cert => "CA bundle",
            EditField::Packages => "system packages",
            EditField::CondaPackages => "conda packages",
            EditField::Dotfiles => "dotfiles",
            EditField::MountHome => "persistent home",
            EditField::Default => "default",
        }
    }

    /// The field's current value, rendered for the summary.
    pub(super) fn value(self, plan: &NewPlan) -> String {
        let list_or_none = |xs: &[String]| if xs.is_empty() { "none".to_string() } else { xs.join(" ") };
        match self {
            EditField::Dev => plan.dev_source.clone().unwrap_or_else(|| "none".to_string()),
            EditField::Name => plan.name.clone(),
            EditField::Version => plan.requested_version.as_deref().unwrap_or("latest").to_string(),
            EditField::Scope => if plan.scope == Scope::System { "system" } else { "local" }.to_string(),
            EditField::Langs => list_or_none(&plan.lang),
            EditField::Cert => plan.cert_bundle.clone().unwrap_or_else(|| "none".to_string()),
            EditField::Packages => list_or_none(&plan.system_packages),
            EditField::CondaPackages => list_or_none(&plan.conda_packages),
            EditField::Dotfiles => plan.dotfiles.clone().unwrap_or_else(|| "none".to_string()),
            EditField::MountHome => plan.mount_home.clone().unwrap_or_else(|| "none".to_string()),
            EditField::Default => if plan.make_default { "yes" } else { "no" }.to_string(),
        }
    }

    /// Re-prompt for this field, updating the plan in place. Esc / Ctrl-C at a
    /// field prompt propagates as `Cancelled`, aborting the whole session.
    fn edit(self, plan: &mut NewPlan) -> prompt::Result<()> {
        match self {
            // Re-select the source; keeps the current one if the user cancels
            // (dev-ness itself is fixed once the session starts).
            EditField::Dev => {
                if let Some(src) = interactive_choose_dev()? {
                    plan.dev_source = Some(src);
                }
            }
            // Seed with the current name; a blank re-entry keeps it.
            EditField::Name => {
                let mut candidate = prompt::text_editable("name", &plan.name)?;
                loop {
                    match resolve_new_env_name(plan.scope, Some(candidate.clone()), plan.requested_version.as_deref()) {
                        Ok(name) => {
                            plan.name = name;
                            break;
                        }
                        Err(e) => eprintln!("  {e}"),
                    }
                    let next = prompt::text("Enter a different name (blank to keep current)", "")?;
                    let next = next.trim().to_string();
                    if next.is_empty() {
                        break;
                    }
                    candidate = next;
                }
            }
            EditField::Version => {
                plan.requested_version =
                    interactive_choose_version(plan.requested_version.as_deref(), plan.cert_bundle.as_deref())?
            }
            EditField::Scope => plan.scope = interactive_choose_scope()?,
            EditField::Langs => {
                let scripts = supports_script_langs(Substrate::of(plan.backend));
                plan.lang = interactive_choose_langs(scripts, &plan.lang)?;
            }
            EditField::Cert => {
                plan.cert_bundle = interactive_choose_cert_bundle(plan.cert_bundle.as_deref())?
            }
            EditField::Packages => {
                plan.system_packages =
                    prompt_package_file("System (apt) packages file (blank for none)")?;
            }
            EditField::CondaPackages => {
                plan.conda_packages =
                    prompt_package_file("Conda packages file (blank for none)")?;
            }
            // Dotfiles and a mounted home are exclusive: a dotfiles copy into a
            // host home would overwrite the user's own files there. Choosing one
            // clears the other.
            EditField::Dotfiles => {
                plan.dotfiles = interactive_choose_dotfiles(plan.dotfiles.as_deref())?;
                if plan.dotfiles.is_some() && plan.mount_home.take().is_some() {
                    eprintln!("  Cleared the mounted home (dotfiles and a mounted home are exclusive).");
                }
            }
            EditField::MountHome => {
                plan.mount_home = interactive_choose_mount_home(plan.mount_home.as_deref())?;
                if plan.mount_home.is_some() && plan.dotfiles.take().is_some() {
                    eprintln!("  Cleared the dotfiles copy (dotfiles and a mounted home are exclusive).");
                }
            }
            EditField::Default => {
                let current = environment::resolve_default_environment().ok().map(|(n, _, _)| n);
                plan.make_default = interactive_choose_set_default(current.as_deref())?;
            }
        }
        Ok(())
    }
}

/// The editable fields for a plan, in display order. Scope and system packages
/// apply to container backends, the home settings to docker/podman. A dev env
/// adds its source and drops scope (dev envs are local-only).
fn confirm_fields(plan: &NewPlan) -> Vec<EditField> {
    let is_container = matches!(plan.backend, Backend::Container(_));
    let substrate = Substrate::of(plan.backend);
    let is_dev = plan.dev_source.is_some();
    let mut fields = Vec::new();
    if is_dev {
        fields.push(EditField::Dev);
    }
    fields.push(EditField::Name);
    fields.push(EditField::Version);
    // Dev envs are local-scope only, so scope is not offered for them.
    if is_container && !is_dev {
        fields.push(EditField::Scope);
    }
    fields.push(EditField::Langs);
    // The CA bundle applies on every backend (host solves and image builds).
    fields.push(EditField::Cert);
    if supports(substrate, Setting::SystemPackages) {
        fields.push(EditField::Packages);
    }
    // Conda packages work on every backend (they land in the pixi solve, not the
    // image), so they are always offered.
    fields.push(EditField::CondaPackages);
    if supports(substrate, Setting::MountHome) {
        fields.push(EditField::MountHome);
    }
    if supports(substrate, Setting::Dotfiles) {
        fields.push(EditField::Dotfiles);
    }
    fields.push(EditField::Default);
    fields
}

/// Show the resolved plan as an inquire review list and let the user edit any
/// setting or confirm. The first row confirms; the rest re-open a field's prompt.
/// Returns true to proceed. Esc / Ctrl-C propagates as `Cancelled`. The chosen
/// backend is fixed here (restart `new` to change it), so the field set is stable.
fn interactive_confirm(plan: &mut NewPlan) -> prompt::Result<bool> {
    loop {
        let fields = confirm_fields(plan);
        let mut rows = Vec::with_capacity(fields.len() + 1);
        rows.push("Confirm & create".to_string());
        for f in &fields {
            rows.push(format!("{}: {}", f.label(plan), f.value(plan)));
        }
        let ix = prompt::select_indexed("Review (edit a field, or confirm)", rows, 0)?;
        if ix == 0 {
            return Ok(true);
        }
        fields[ix - 1].edit(plan)?;
    }
}

/// Which root a setup-file path is written against when it lies under both.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PathAnchor {
    /// Project-adjacent inputs (dotfiles, a CA bundle, a source tree): the
    /// working directory the setup file is written into.
    Cwd,
    /// A mounted home: a durable location, normally under `$HOME`, that has no
    /// relation to wherever `mim new` happened to run.
    Home,
}

/// Render an absolute path for the setup file against `cwd` and `home`, in the
/// order `prefer` asks for, falling back to the other root and then to the path
/// itself. The home form is `~`-prefixed, which `expand_tilde` reads back, and
/// the cwd form is a plain relative path, which every path input already
/// resolves against the working directory -- so both round-trip.
///
/// Only descendants are rewritten: a path elsewhere is left absolute rather than
/// spelled with a chain of `..`, which is neither shorter nor clearer.
fn render_setup_path(
    abs: &std::path::Path,
    cwd: Option<&std::path::Path>,
    home: Option<&std::path::Path>,
    prefer: PathAnchor,
) -> String {
    let under = |root: Option<&std::path::Path>, prefix: &str| -> Option<String> {
        let rest = abs.strip_prefix(root?).ok()?;
        Some(match (rest.as_os_str().is_empty(), prefix) {
            (true, "") => ".".to_string(),
            (true, p) => p.to_string(),
            (false, "") => rest.to_string_lossy().into_owned(),
            (false, p) => format!("{p}/{}", rest.to_string_lossy()),
        })
    };
    let by_cwd = || under(cwd, "");
    let by_home = || under(home, "~");
    match prefer {
        PathAnchor::Cwd => by_cwd().or_else(by_home),
        PathAnchor::Home => by_home().or_else(by_cwd),
    }
    .unwrap_or_else(|| abs.to_string_lossy().into_owned())
}

/// `render_setup_path` against this process's working and home directories,
/// taking a raw plan value (which may be `~`-spelled or relative).
fn setup_path(raw: &str, prefer: PathAnchor) -> String {
    let abs = absolutize(&expand_tilde(raw));
    render_setup_path(
        &abs,
        std::env::current_dir().ok().as_deref(),
        dirs::home_dir().as_deref(),
        prefer,
    )
}

/// A flat, flag-shaped snapshot of a confirmed `new` plan, written as JSON for
/// local reproducibility. Package lists are stored by value (self-contained).
/// Every path is written in its most portable form (see `setup_path`) rather
/// than as the absolute host path mim uses internally: the file is meant to be
/// readable and shareable, and an absolute path leaks the account it was made
/// on. A path outside both the working directory and the home directory is still
/// written absolute -- portability past that point is the user's call.
/// `schema`/`mim_version` head the file for a future `--from-setup` importer.
#[derive(serde::Serialize)]
struct SetupFile {
    pub(crate) schema: &'static str,
    pub(crate) mim_version: &'static str,
    pub(crate) name: String,
    /// `None` tracks the latest release.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) morloc_version: Option<String>,
    /// `native`, or a container engine name (`podman`/`docker`/`apptainer`).
    pub(crate) engine: String,
    pub(crate) scope: String,
    pub(crate) languages: Vec<String>,
    pub(crate) system_packages: Vec<String>,
    pub(crate) conda_packages: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dotfiles: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mount_home: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cert_bundle: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dev_source: Option<String>,
    pub(crate) set_default: bool,
}

impl SetupFile {
    pub(super) fn from_plan(p: &NewPlan) -> Self {
        // Destructure without `..` so adding a NewPlan field forces a decision here
        // rather than silently dropping it from the saved snapshot.
        let NewPlan {
            scope,
            backend,
            name,
            requested_version,
            lang,
            system_packages,
            conda_packages,
            dotfiles,
            mount_home,
            make_default,
            dev_source,
            cert_bundle,
        } = p;
        let engine = match backend {
            Backend::Native => "native".to_string(),
            Backend::Container(e) => e.name().to_string(),
        };
        SetupFile {
            schema: "morloc-env-setup/1",
            mim_version: env!("CARGO_PKG_VERSION"),
            name: name.clone(),
            morloc_version: requested_version.clone(),
            engine,
            scope: if *scope == Scope::System { "system" } else { "local" }.to_string(),
            languages: lang.clone(),
            system_packages: system_packages.clone(),
            conda_packages: conda_packages.clone(),
            dotfiles: dotfiles.as_deref().map(|p| setup_path(p, PathAnchor::Cwd)),
            mount_home: mount_home.as_deref().map(|p| setup_path(p, PathAnchor::Home)),
            cert_bundle: cert_bundle.as_deref().map(|p| setup_path(p, PathAnchor::Cwd)),
            dev_source: dev_source.as_deref().map(|p| setup_path(p, PathAnchor::Cwd)),
            set_default: *make_default,
        }
    }
}

/// After confirmation, optionally write the settings to a JSON file (a path is
/// prompted, defaulting to `<name>-setup.json`) for local reuse.
fn offer_save_setup(plan: &NewPlan) -> prompt::Result<()> {
    if !prompt::confirm("Save these settings to a JSON file (for local reuse)?", false)? {
        return Ok(());
    }
    let default = format!("{}-setup.json", plan.name);
    let json = match serde_json::to_string_pretty(&SetupFile::from_plan(plan)) {
        Ok(j) => j,
        Err(e) => {
            eprintln!("  could not serialize settings: {e}");
            return Ok(());
        }
    };
    let body = format!("{json}\n");
    loop {
        let answer = prompt::text("Setup file path", &default)?;
        // A whitespace-only entry folds to the default (a bare Enter already
        // returns the default via inquire's with_default).
        let target = answer.trim();
        let target = if target.is_empty() { default.as_str() } else { target };
        let path = expand_tilde(target);
        // Confirm before clobbering an existing file.
        if path.exists()
            && !prompt::confirm(&format!("{} exists; overwrite?", path.display()), false)?
        {
            continue;
        }
        match std::fs::write(&path, &body) {
            Ok(()) => {
                eprintln!("  Wrote {}", path.display());
                return Ok(());
            }
            Err(e) => eprintln!("  cannot write {}: {e}", path.display()),
        }
    }
}

/// Run the interactive `new` session and adapt its cancel signal: a confirmed Esc
/// cancel or Ctrl-C at any prompt returns `Ok(None)` (the caller prints
/// "Cancelled" and exits), while a genuine prompt/validation failure propagates.
pub(crate) fn interactive_new_session(input: NewSessionInput) -> Result<Option<NewPlan>> {
    match run_new_session(input) {
        Ok(plan) => Ok(Some(plan)),
        Err(prompt::PromptError::Cancelled) => Ok(None),
        Err(prompt::PromptError::Other(e)) => Err(e),
    }
}

/// The prompt-driven body of the session. Prompts in order for dev source,
/// version, backend, languages, CA bundle (firewall), system/conda packages,
/// scope, persistent home, dotfiles, name, and default; any dimension fixed by a
/// flag skips its prompt. Returns the resolved plan, or `Cancelled` if the user
/// aborts.
fn run_new_session(input: NewSessionInput) -> prompt::Result<NewPlan> {
    let NewSessionInput {
        name,
        cli_version,
        cli_engine,
        cli_lang,
        cli_system_package,
        cli_conda_package,
        cli_system,
        cli_dotfiles,
        cli_mount_home,
        cli_set_default,
        cli_dev,
        cli_cert_bundle,
    } = input;

    // 0. Dev mode (build from a source tree). A dev env is container-only
    //    and local-scope; it forces those choices below.
    let dev_source = match cli_dev {
        Some(p) => Some(
            resolve_dev_source(&p)
                .map_err(ManagerError::EnvError)?
                .to_string_lossy()
                .into_owned(),
        ),
        None => interactive_choose_dev()?,
    };
    let is_dev = dev_source.is_some();

    // 1. CA bundle (corporate firewall), first: the version check below is a
    //    download (PROV-9). Skipped when passed on the CLI.
    let cert_bundle = match cli_cert_bundle {
        Some(c) => Some(c),
        None => interactive_choose_cert_bundle(None)?,
    };

    // 1b. Version. For a dev env this is the stdlib/library base.
    let requested_version = match cli_version {
        Some(v) => Some(v),
        None => interactive_choose_version(None, cert_bundle.as_deref())?,
    };

    // 2. Backend. A dev env must be a container (native is greyed / rejected).
    let backend = match cli_engine {
        Some(EngineArg::None) => {
            if is_dev {
                refuse(Substrate::Native, Setting::Dev)?;
            }
            let profile = hostprobe::probe_host();
            if !profile.native_capable {
                return Err(ManagerError::EnvError(format!(
                    "the native backend is not available on this host: {}",
                    profile.reason
                ))
                .into());
            }
            Backend::Native
        }
        Some(e) => {
            let eng: ContainerEngine = e.into();
            if is_dev {
                refuse(Substrate::of_engine(eng), Setting::Dev)?;
            }
            check_docker_socket(eng);
            Backend::Container(eng)
        }
        None => interactive_choose_backend(is_dev)?,
    };
    let is_container = matches!(backend, Backend::Container(_));
    let substrate = Substrate::of(backend);
    let scripts = supports_script_langs(substrate);

    // 3. Languages to PIN (checkbox multi-select; none pre-checked -- the baseline
    //    is opt-in, and unpinned languages are provisioned on demand at build time).
    let lang = if cli_lang.is_empty() {
        interactive_choose_langs(scripts, &[])?
    } else {
        cli_lang
    };

    // 4. System packages (container backends only). Native has no image to bake
    //    packages into, so the prompt is skipped there. A --system-packages passed
    //    on the CLI for a native backend is an error (mirrors the non-interactive
    //    path), not a silently-dropped flag.
    let system_packages = if !cli_system_package.is_empty() {
        refuse(Substrate::of(backend), Setting::SystemPackages)?;
        cli_system_package
    } else if supports(substrate, Setting::SystemPackages) {
        prompt_package_file("System (apt) packages file (blank for none)")?
    } else {
        Vec::new()
    };

    // 4b. Conda packages: utilities folded into the pixi solve. Unlike system
    //     packages these work on every backend (native included), so a file is
    //     always prompted when not given on the CLI.
    let conda_packages = if !cli_conda_package.is_empty() {
        cli_conda_package
    } else {
        prompt_package_file("Conda packages file (blank for none)")?
    };

    // 5. Scope. Offered interactively only for container backends; a native env
    //    is user-scoped unless --system was passed explicitly. Dev envs are
    //    local-scope only (they point at one user's host source checkout).
    let scope = if is_dev {
        if cli_system {
            return Err(dev_is_local_scope_only().into());
        }
        Scope::Local
    } else if cli_system {
        Scope::System
    } else if is_container {
        interactive_choose_scope()?
    } else {
        Scope::Local
    };

    // 6. Home. Both settings apply only to docker/podman (the only backends that
    //    own a per-env home), and they are exclusive: a persistent home replaces
    //    the env home with a host directory, so copying dotfiles over it would
    //    overwrite the user's own files there. The persistent home is asked
    //    first; choosing one skips the dotfiles prompt entirely. Either flag on a
    //    non-OCI backend is an error.
    if cli_mount_home.is_some() {
        refuse(Substrate::of(backend), Setting::MountHome)?;
    }
    let mount_home = match cli_mount_home {
        Some(m) => Some(m),
        None if supports(substrate, Setting::MountHome) && cli_dotfiles.is_none() => {
            interactive_choose_mount_home(None)?
        }
        None => None,
    };
    let dotfiles = match cli_dotfiles {
        Some(d) => Some(d),
        None if supports(substrate, Setting::Dotfiles) && mount_home.is_none() => interactive_choose_dotfiles(None)?,
        None => None,
    };
    if dotfiles.is_some() {
        refuse(Substrate::of(backend), Setting::Dotfiles)?;
    }

    // 7. Name (existence checked against the chosen scope).
    let name = match name {
        Some(n) => resolve_new_env_name(scope, Some(n), requested_version.as_deref())?,
        None => match interactive_choose_name(scope, requested_version.as_deref(), is_dev)? {
            Some(n) => n,
            None => return Err(prompt::PromptError::Cancelled),
        },
    };

    // 8. Default.
    let make_default = if cli_set_default {
        true
    } else {
        let current_default = environment::resolve_default_environment().ok().map(|(n, _, _)| n);
        interactive_choose_set_default(current_default.as_deref())?
    };

    let mut plan = NewPlan {
        scope,
        backend,
        name,
        requested_version,
        lang,
        mount_home,
        system_packages,
        conda_packages,
        dotfiles,
        make_default,
        dev_source,
        cert_bundle,
    };

    if !interactive_confirm(&mut plan)? {
        return Err(prompt::PromptError::Cancelled);
    }
    // Optionally snapshot the settings for local reuse. Declining the save (answer
    // No) proceeds; a confirmed Esc cancel or Ctrl-C here still aborts the whole
    // wizard, honoring the documented Ctrl-C contract.
    offer_save_setup(&plan)?;
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_lang_pins_keeps_pins_and_adds_bare() {
        let current = vec!["py@3.12".to_string(), "r".to_string()];
        // A kept, pinned language retains its pin; a newly-added one is bare.
        assert_eq!(merge_lang_pins(&["py", "cpp"], &current), vec!["py@3.12", "cpp"]);
        // Dropping a language yields only the chosen ones.
        assert_eq!(merge_lang_pins(&["r"], &current), vec!["r".to_string()]);
        // With no prior pins, everything is bare (first-pass selection).
        assert_eq!(merge_lang_pins(&["py", "r"], &[]), vec!["py", "r"]);
    }

    #[test]
    fn setup_file_serializes_flat_and_omits_empty_version() {
        let plan = NewPlan {
            scope: Scope::Local,
            backend: Backend::Container(ContainerEngine::Podman),
            name: "demo".to_string(),
            requested_version: None,
            lang: vec!["py".to_string(), "cpp".to_string()],
            system_packages: vec!["jq".to_string()],
            conda_packages: vec![],
            dotfiles: None,
            mount_home: None,
            make_default: true,
            dev_source: None,
            cert_bundle: None,
        };
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&SetupFile::from_plan(&plan)).unwrap())
                .unwrap();
        assert_eq!(v["schema"], "morloc-env-setup/1");
        assert_eq!(v["engine"], "podman");
        assert_eq!(v["scope"], "local");
        assert_eq!(v["languages"], serde_json::json!(["py", "cpp"]));
        assert_eq!(v["system_packages"], serde_json::json!(["jq"]));
        assert_eq!(v["set_default"], true);
        // `None` fields are omitted, not rendered as null.
        assert!(v.get("morloc_version").is_none());
        assert!(v.get("dotfiles").is_none());
        assert!(v.get("cert_bundle").is_none());
    }

    #[test]
    fn setup_file_records_native_engine_and_version() {
        let plan = NewPlan {
            scope: Scope::System,
            backend: Backend::Native,
            name: "v0.98.0".to_string(),
            requested_version: Some("0.98.0".to_string()),
            lang: vec![],
            system_packages: vec![],
            conda_packages: vec![],
            dotfiles: None,
            mount_home: None,
            make_default: false,
            dev_source: None,
            cert_bundle: None,
        };
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&SetupFile::from_plan(&plan)).unwrap())
                .unwrap();
        assert_eq!(v["engine"], "native");
        assert_eq!(v["scope"], "system");
        assert_eq!(v["morloc_version"], "0.98.0");
    }

    #[test]
    fn setup_paths_hide_the_account_they_were_made_on() {
        let cwd = std::path::Path::new("/home/ada/projects/demo");
        let home = std::path::Path::new("/home/ada");
        let render = |p: &str, a: PathAnchor| {
            render_setup_path(std::path::Path::new(p), Some(cwd), Some(home), a)
        };
        // Project-adjacent inputs anchor on the working directory...
        assert_eq!(render("/home/ada/projects/demo/mydots", PathAnchor::Cwd), "mydots");
        assert_eq!(render("/home/ada/projects/demo", PathAnchor::Cwd), ".");
        // ...and fall back to the home form when they sit outside it.
        assert_eq!(render("/home/ada/dotfiles", PathAnchor::Cwd), "~/dotfiles");
        // A mounted home prefers the home form even when it is under the cwd,
        // since it is a durable location, not a project input.
        assert_eq!(
            render("/home/ada/projects/demo/envhome", PathAnchor::Home),
            "~/projects/demo/envhome"
        );
        assert_eq!(render("/home/ada", PathAnchor::Home), "~");
        // Outside both roots there is nothing to hide behind; left absolute
        // rather than spelled with a chain of `..`.
        assert_eq!(render("/etc/ssl/certs/corp.pem", PathAnchor::Cwd), "/etc/ssl/certs/corp.pem");
        // No home or cwd known (a daemon-ish environment): still absolute.
        assert_eq!(
            render_setup_path(
                std::path::Path::new("/home/ada/dotfiles"),
                None,
                None,
                PathAnchor::Cwd
            ),
            "/home/ada/dotfiles"
        );
    }

    #[test]
    fn setup_file_writes_no_absolute_paths_for_home_inputs() {
        let home = dirs::home_dir().expect("a home directory");
        let plan = NewPlan {
            scope: Scope::Local,
            backend: Backend::Container(ContainerEngine::Podman),
            name: "demo".to_string(),
            requested_version: None,
            lang: Vec::new(),
            system_packages: Vec::new(),
            conda_packages: Vec::new(),
            dotfiles: Some(home.join("mydots").to_string_lossy().into_owned()),
            mount_home: Some(home.join("morloc-homes/demo").to_string_lossy().into_owned()),
            make_default: false,
            dev_source: None,
            cert_bundle: None,
        };
        let v: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&SetupFile::from_plan(&plan)).unwrap())
                .unwrap();
        assert_eq!(v["mount_home"], "~/morloc-homes/demo");
        assert!(
            !v["dotfiles"].as_str().unwrap().starts_with('/'),
            "a path under $HOME must not be written absolute: {}",
            v["dotfiles"]
        );
    }

    #[test]
    fn oci_review_lists_the_persistent_home_before_dotfiles() {
        let plan = NewPlan {
            scope: Scope::Local,
            backend: Backend::Container(ContainerEngine::Podman),
            name: "demo".to_string(),
            requested_version: None,
            lang: Vec::new(),
            system_packages: Vec::new(),
            conda_packages: Vec::new(),
            dotfiles: None,
            mount_home: Some("/host/homes/demo".to_string()),
            make_default: false,
            dev_source: None,
            cert_bundle: None,
        };
        let labels: Vec<&str> = confirm_fields(&plan).iter().map(|f| f.label(&plan)).collect();
        let home = labels.iter().position(|l| *l == "persistent home").unwrap();
        let dots = labels.iter().position(|l| *l == "dotfiles").unwrap();
        assert!(home < dots, "the home settings follow the prompt order: {labels:?}");
        assert_eq!(EditField::MountHome.value(&plan), "/host/homes/demo");
        // An apptainer/native plan owns no per-env home, so neither is offered.
        let native = NewPlan { backend: Backend::Native, mount_home: None, ..plan };
        let labels: Vec<&str> = confirm_fields(&native).iter().map(|f| f.label(&native)).collect();
        assert!(!labels.contains(&"persistent home"));
        assert!(!labels.contains(&"dotfiles"));
    }
}
