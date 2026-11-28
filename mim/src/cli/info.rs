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
