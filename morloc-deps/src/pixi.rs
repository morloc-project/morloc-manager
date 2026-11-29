//! Lower a set of `EnvSpec`s to a pixi (conda) project manifest (`pixi.toml`).
//!
//! An environment's pixi manifest is the union of the language toolchains and
//! native packages required by every program installed into it. This module
//! only *generates* the manifest; the pixi solve (run elsewhere) is what decides
//! purity -- whether every compiled dependency resolves from one coherent world.
//!
//! Mapping decisions:
//!   * Language toolchains -> conda `[dependencies]` (py->python, cpp->cxx-compiler,
//!     rust->rust, r->r-base, futhark->futhark).
//!   * Python packages: `pypi` -> `[pypi-dependencies]` (uv), `conda` -> conda
//!     `[dependencies]`; local and vendored paths -> pypi path entries.
//!   * R conda packages -> `r-<name>` on conda-forge, the name as written on
//!     another channel.
//!   * C++ packages and system libs -> conda `[dependencies]`.
//!   * Rust packages are EXCLUDED: cargo (crates.io) owns them, resolved
//!     in-world when the pool is built. Only the toolchain appears here.
//!   * Package names are used as-is (no conda-name-mapping table yet); an
//!     unresolvable name surfaces at solve time as an impurity/escalation.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::sandbox::sh_quote;

use crate::envspec::{EnvSpec, PackageReq};
use crate::error::{DepsError, Result};
use crate::langsupport::LangSupport;

/// The universal default conda channel and highest strict-priority base. An
/// omitted per-dep channel means this; it is the sole entry in `default_channels`.
const CONDA_FORGE: &str = "conda-forge";

/// The pixi `[workspace] name`, rendered as a FIXED constant so the manager and the
/// in-env agent -- which derive the env name from different sources -- never emit a
/// divergent `name =` line (see `render_manifest`). Cosmetic to the solve.
const WORKSPACE_NAME: &str = "morloc-env";

/// Set the portable CA-bundle environment variables on a pixi/bash command so it
/// trusts a corporate CA behind a TLS-inspection firewall. A no-op when no
/// bundle is configured; see [`crate::cert`].
fn apply_cert_env(cmd: &mut Command, ssl_cert_file: Option<&Path>) {
    if let Some(path) = ssl_cert_file {
        for (k, v) in crate::cert::cert_env_pairs(&path.to_string_lossy()) {
            cmd.env(k, v);
        }
    }
}

/// Inputs for rendering an environment's pixi manifest.
pub struct PixiManifestInput<'a> {
    /// conda platform: "linux-64" | "osx-64" | "osx-arm64".
    pub platform: &'a str,
    /// conda channels, in priority order (typically just ["conda-forge"]).
    pub channels: &'a [String],
    /// The union of requirements of every program installed into this env.
    pub specs: &'a [EnvSpec],
    /// morloc's own language-support table (`morloc lang-support`): the core
    /// toolchain, per-language binder requirements, and supported runtime version
    /// ranges. Injected into, and clamps, the manifest.
    pub lang_support: &'a LangSupport,
}

/// The conda package name for a dependency. On conda-forge (the default channel)
/// an R package is a `r-<lowercase>` feedstock; on any other channel the author
/// writes the exact conda name (e.g. `bioconductor-deseq2`), so it passes through
/// literally. Non-R packages always use the name as written.
fn conda_name(channel: Option<&str>, lang: &str, pkg: &str) -> String {
    let is_conda_forge = matches!(channel, None | Some(CONDA_FORGE));
    if lang == "r" && is_conda_forge {
        format!("r-{}", pkg.to_lowercase())
    } else {
        pkg.to_string()
    }
}

/// Merge two channels for the same conda package. A channel is a provenance
/// choice and is NOT intersectable: an explicit channel beats `None` (an unstated
/// conda-forge default), equal channels coalesce, but two DIFFERENT explicit
/// channels are a hard conflict (naming the package).
fn merge_channel(name: &str, a: Option<&str>, b: Option<&str>) -> Result<Option<String>> {
    match (a, b) {
        (None, x) | (x, None) => Ok(x.map(str::to_string)),
        (Some(x), Some(y)) if x == y => Ok(Some(x.to_string())),
        (Some(x), Some(y)) => Err(DepsError::Env(format!(
            "conflicting conda channels for dependency '{name}': '{x}' vs '{y}'. \
             A package can be drawn from only one channel across all programs in an \
             environment."
        ))),
    }
}

/// A version match-spec as a boolean formula in disjunctive normal form: an OR of
/// AND-groups. conda/pixi match-specs use `|` for OR (the lowest-precedence
/// operator) and `,` for AND, so `>=1.0,<2|>=3` is `(>=1.0 AND <2) OR (>=3)` and
/// parses to `[["<2", ">=1.0"], [">=3"]]`. Atoms are sorted+deduplicated within a
/// group and the groups are sorted+deduplicated between, so two formulas that are
/// logically equal (AND and OR are both commutative) share one byte-identical
/// rendering. An empty AND-group is always-true (`*`).
type Dnf = Vec<Vec<String>>;

/// Parse a match-spec constraint into DNF. `*` (any version) and empty atoms are
/// the AND-identity, so they drop out of their group; a group left with no atoms
/// is the always-true group that `render_dnf` collapses back to `*`.
fn parse_dnf(constraint: &str) -> Dnf {
    constraint
        .split('|')
        .map(|clause| {
            let mut atoms: Vec<String> = clause
                .split(',')
                .map(str::trim)
                .filter(|a| !a.is_empty() && *a != "*")
                .map(str::to_string)
                .collect();
            atoms.sort_unstable();
            atoms.dedup();
            atoms
        })
        .collect()
}

/// Intersect (logical AND) two DNF formulas: the product of their AND-groups, each
/// product element the union of one group from each side. This is the correct
/// distribution of `(a|b) AND c` into `(a,c)|(b,c)`, which a naive comma-join
/// would get wrong under conda's `,`-binds-tighter-than-`|` precedence.
fn intersect_dnf(a: &Dnf, b: &Dnf) -> Dnf {
    let mut groups: Dnf = Vec::new();
    for ga in a {
        for gb in b {
            let mut group: Vec<String> = ga.iter().chain(gb).cloned().collect();
            group.sort_unstable();
            group.dedup();
            groups.push(group);
        }
    }
    groups.sort_unstable();
    groups.dedup();
    groups
}

/// Render a DNF formula back to a canonical match-spec string. A single always-true
/// (empty) AND-group makes the whole disjunction true, so it collapses to `*`;
/// otherwise atoms join with `,` (AND) within a group and groups join with `|`
/// (OR), in the sorted order the DNF already carries.
fn render_dnf(groups: &Dnf) -> String {
    if groups.iter().any(|g| g.is_empty()) {
        return "*".to_string();
    }
    groups
        .iter()
        .map(|g| g.join(","))
        .collect::<Vec<_>>()
        .join("|")
}

/// Combine two version constraints for the same package by logical intersection.
/// A `*` (any) or identical side is returned verbatim -- there is nothing to
/// intersect, so this just skips the DNF round-trip; the stored value is normalized
/// for output later by `canonical_constraint` (at render and digest time), not here.
/// A genuine intersection of two different specs goes through the DNF, so the result
/// is independent of merge order and correct even when a spec contains `|`.
fn merge_constraint(existing: &str, incoming: &str) -> String {
    if existing == incoming || incoming == "*" {
        existing.to_string()
    } else if existing == "*" {
        incoming.to_string()
    } else {
        render_dnf(&intersect_dnf(&parse_dnf(existing), &parse_dnf(incoming)))
    }
}

/// Canonicalize a single constraint string (sort/dedup atoms and OR-groups) WITHOUT
/// intersecting anything. Applied at render AND digest time so a package's value is a
/// pure function of its atom set -- independent of how many merges produced it, so a
/// constraint stored verbatim from a single spec and the same constraint stored via a
/// merge canonicalize identically. That is what makes `requirement_digest` (the
/// coherence key) order-independent, so the manager's and agent's worlds compare
/// equal instead of forcing a spurious make-time re-solve.
fn canonical_constraint(constraint: &str) -> String {
    render_dnf(&parse_dnf(constraint))
}

/// A pypi (`[pypi-dependencies]`) requirement: a version match-spec, or a local
/// filesystem-path dependency (uv editable/plain install). The path is either the
/// absolute real path of a live source or a `./`-relative path inside the pixi
/// project dir (an installed snapshot); pixi resolves a relative path against
/// pixi.toml's dir, and a module-relative path from the compiler must never
/// reach here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PypiReq {
    Version(String),
    Local { path: String, editable: bool },
}

/// Insert or merge a pypi requirement. Two version specs intersect
/// (`merge_constraint`); two identical local paths coalesce (editable if either
/// is); any other pairing (version vs local, or two different local paths for one
/// name) is a hard conflict.
fn insert_pypi(map: &mut BTreeMap<String, PypiReq>, name: &str, req: PypiReq) -> Result<()> {
    use std::collections::btree_map::Entry;
    match map.entry(name.to_string()) {
        Entry::Vacant(v) => {
            v.insert(req);
        }
        Entry::Occupied(mut o) => {
            let merged = match (o.get(), &req) {
                (PypiReq::Version(a), PypiReq::Version(b)) => PypiReq::Version(merge_constraint(a, b)),
                (PypiReq::Local { path: a, editable: ea }, PypiReq::Local { path: b, editable: eb })
                    if a == b =>
                {
                    PypiReq::Local { path: a.clone(), editable: *ea || *eb }
                }
                _ => {
                    return Err(DepsError::Env(format!(
                        "conflicting pypi requirements for '{name}': a package cannot be both a \
                         version dependency and a local path, and two programs in one environment \
                         cannot use local sources with DIFFERENT contents under the same \
                         distribution name '{name}' ({a} vs {b}). Rename one distribution, or \
                         install them into separate environments.",
                        a = describe_pypi(o.get()),
                        b = describe_pypi(&req)
                    )))
                }
            };
            *o.get_mut() = merged;
        }
    }
    Ok(())
}

/// A pypi requirement as named in a conflict message.
fn describe_pypi(req: &PypiReq) -> String {
    match req {
        PypiReq::Version(c) => format!("version '{c}'"),
        PypiReq::Local { path, editable: true } => format!("editable path '{path}'"),
        PypiReq::Local { path, editable: false } => format!("path '{path}'"),
    }
}

/// Insert or merge a conda dependency (constraint + channel). Constraints
/// intersect (`merge_constraint`); channels merge under `merge_channel`, which
/// errors on two different explicit channels for one package.
fn insert_merged_conda(
    map: &mut BTreeMap<String, (String, Option<String>)>,
    name: &str,
    constraint: &str,
    channel: Option<&str>,
) -> Result<()> {
    use std::collections::btree_map::Entry;
    match map.entry(name.to_string()) {
        Entry::Vacant(v) => {
            v.insert((constraint.to_string(), channel.map(str::to_string)));
        }
        Entry::Occupied(mut o) => {
            let (c, existing) = o.get_mut();
            *c = merge_constraint(c, constraint);
            *existing = merge_channel(name, existing.as_deref(), channel)?;
        }
    }
    Ok(())
}

/// Split a conda match-spec into its package name and version constraint: the
/// name is the leading run up to the first version operator (`= < > ! ~`) or
/// whitespace, the remainder the constraint (`"*"` when absent), e.g.
/// `numpy>=1.22,<3` -> ("numpy", ">=1.22,<3"). Commas stay in the constraint --
/// conda's AND operator belongs in the version value, not split into a second key.
pub fn split_conda_matchspec(spec: &str) -> (&str, &str) {
    let spec = spec.trim();
    let end = spec
        .find(|c: char| matches!(c, '=' | '<' | '>' | '!' | '~' | ' ' | '\t'))
        .unwrap_or(spec.len());
    let name = spec[..end].trim();
    let constraint = spec[end..].trim();
    if constraint.is_empty() {
        (name, "*")
    } else {
        (name, constraint)
    }
}

impl RequirementSet {
    /// Add a user conda match-spec to the solve, merging name+constraint through
    /// `insert_merged_conda` like every other conda dependency. Conda-forge only.
    pub fn add_conda_spec(&mut self, spec: &str) -> Result<()> {
        let (name, constraint) = split_conda_matchspec(spec);
        if name.is_empty() {
            return Err(DepsError::Env(format!(
                "invalid conda package spec '{spec}': no package name"
            )));
        }
        insert_merged_conda(&mut self.conda, name, constraint, None)
    }

    /// Fold a list of env-level conda extras into the solve (see `add_conda_spec`).
    /// The one entry point for user conda utilities, so the manager (after its own
    /// `resolve_requirements`) and the in-env agent (`EnvContext::rendered_manifest`)
    /// apply them identically -- the two paths rendering a different manifest is the
    /// exact drift that lets a make-time re-solve prune these packages.
    pub fn add_conda_specs(&mut self, specs: &[String]) -> Result<()> {
        for spec in specs {
            self.add_conda_spec(spec)?;
        }
        Ok(())
    }
}

/// Aggregate all specs into (conda dependencies, pypi dependencies) maps,
/// clamped and injected against morloc's language-support table. Every injected
/// dependency (toolchain, runtime, binder, system lib) rides on conda-forge
/// (channel `None`); only a program's own conda package may carry an explicit
/// channel. Fails on a cross-program channel conflict for one package.
fn aggregate(
    specs: &[EnvSpec],
    support: &LangSupport,
) -> Result<(BTreeMap<String, (String, Option<String>)>, BTreeMap<String, PypiReq>)> {
    let mut conda: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
    let mut pypi: BTreeMap<String, PypiReq> = BTreeMap::new();

    // Core toolchain: always required (libmorloc + any shim). Non-optional only.
    for p in &support.toolchain {
        if !p.optional {
            insert_merged_conda(&mut conda, &p.package, &p.constraint, None)?;
        }
    }

    // Dev-only C libraries the compiler's Haskell dependencies link through the
    // active conda toolchain; empty on released envs.
    for spec in &support.dev_conda {
        let (name, constraint) = split_conda_matchspec(spec);
        insert_merged_conda(&mut conda, name, constraint, None)?;
    }

    // Merge each language's author version constraint across all programs.
    let mut lang_author: BTreeMap<String, String> = BTreeMap::new();
    for spec in specs {
        for lang in &spec.languages {
            let c = lang.constraint.as_deref().unwrap_or("*");
            lang_author
                .entry(lang.lang.clone())
                .and_modify(|e| *e = merge_constraint(e, c))
                .or_insert_with(|| c.to_string());
        }
    }

    // For each language a program uses: clamp its runtime version against
    // morloc's supported range and inject morloc's binder requirements.
    for (lang, author_c) in &lang_author {
        match support.languages.get(lang) {
            Some(entry) => {
                if let Some(rt) = &entry.runtime {
                    // clamp: morloc's supported range intersected with the merged
                    // author/abi-lock constraint. `resolve_lang_version` returns the
                    // canonical spec, or a legible conflict error -- so a
                    // contradiction (e.g. an abi-lock pin outside morloc's supported
                    // window, `>=3.10,<3.14` AND `>=3.14,<3.15`) surfaces here rather
                    // than reaching pixi as a cryptic "no candidates" error.
                    let clamped = crate::constraint::resolve_lang_version(
                        lang.as_str(),
                        support.morloc_version.as_str(),
                        Some(author_c.as_str()),
                        None,
                        rt.version.as_str(),
                        "This usually means the interpreter is pinned (to protect \
                         already-built language bindings) to a version morloc no longer \
                         supports. Re-provision to move the interpreter and rebuild the \
                         bindings: `mim update --env <env>`.",
                    )?;
                    insert_merged_conda(&mut conda, &rt.package, &clamped, None)?;
                }
                for p in &entry.requires {
                    if !p.optional {
                        insert_merged_conda(&mut conda, &p.package, &p.constraint, None)?;
                    }
                }
            }
            // Coverage check: a language a program requires that the
            // language-support table does not describe cannot have its toolchain
            // provisioned. Fail closed rather than silently omitting it -- e.g. a
            // lang-support table from a morloc that predates this language.
            None => {
                return Err(DepsError::Env(format!(
                    "program requires language '{lang}', which the current morloc \
                     language-support table does not describe; its toolchain cannot \
                     be provisioned. Upgrade morloc/mim to one that supports '{lang}'."
                )))
            }
        }
    }

    for spec in specs {
        for r in &spec.tools {
            match r {
                PackageReq::Conda { name, constraint, channel } => {
                    insert_merged_conda(&mut conda, name, constraint, channel.as_deref())?
                }
                other => {
                    return Err(DepsError::Env(format!(
                        "tool dependency {other:?} is not a conda package; tools are \
                         provided only from conda channels."
                    )))
                }
            }
        }
        for (lang, reqs) in &spec.packages {
            for r in reqs {
                match r {
                    // R conda feedstocks are named r-<lowercase> ONLY on
                    // conda-forge; on another channel the author's exact name is
                    // used. Other conda packages use the name as written.
                    PackageReq::Conda { name, constraint, channel } => {
                        let channel = channel.as_deref();
                        let cname = conda_name(channel, lang.as_str(), name);
                        insert_merged_conda(&mut conda, &cname, constraint, channel)?;
                    }
                    PackageReq::Pypi { name, constraint } => {
                        insert_pypi(&mut pypi, name, PypiReq::Version(constraint.clone()))?
                    }
                    // cargo owns these; resolved in-world at pool build.
                    PackageReq::Crates { .. } => {}
                    // R CRAN/Bioconductor sources are not yet provisioned. Fail
                    // closed with an actionable message: an envspec carrying a
                    // source this build cannot lower (e.g. one written by a newer
                    // morloc) must not panic or silently drop the dependency.
                    PackageReq::Cran { name, .. } | PackageReq::Bioconductor { name, .. } => {
                        return Err(DepsError::Env(format!(
                            "dependency '{name}' uses an R CRAN/Bioconductor source, which \
                             this mim does not provision (not yet supported). Draw it from \
                             conda-forge (source: conda) or upgrade mim."
                        )))
                    }
                    // An installed snapshot: a plain install from inside the pixi
                    // project dir. Only Python locals are snapshotted.
                    PackageReq::Vendored { name, path } => match lang.as_str() {
                        "py" => insert_pypi(
                            &mut pypi,
                            name,
                            PypiReq::Local { path: format!("./{path}"), editable: false },
                        )?,
                        other => {
                            return Err(DepsError::Env(format!(
                                "vendored dependency '{name}' for language '{other}' is not \
                                 a Python snapshot; the environment's requirements store is \
                                 corrupt."
                            )))
                        }
                    },
                    // Local (filesystem-path) deps. Python lowers to a pixi
                    // editable/plain path entry; Rust local crates are owned by
                    // cargo at pool build (like Crates), so they are dropped here. The path is already the real source
                    // dir (resolved by the caller against the project root).
                    PackageReq::Local { name, path, editable } => match lang.as_str() {
                        "py" => insert_pypi(
                            &mut pypi,
                            name,
                            PypiReq::Local { path: path.clone(), editable: *editable },
                        )?,
                        "rust" => {}
                        other => {
                            return Err(DepsError::Env(format!(
                                "local dependency '{name}' for language '{other}' cannot be \
                                 provisioned (local deps are supported for py and rust)."
                            )))
                        }
                    },
                }
            }
        }

        // System libs: host-provided ones are intentionally left out (they mark
        // impurity, which the solve/escalation handles); everything else is a
        // conda dependency.
        for s in &spec.system {
            if s.provider != "host" {
                insert_merged_conda(&mut conda, &s.name, "*", None)?;
            }
        }
    }

    Ok((conda, pypi))
}

/// A TOML key, quoted (package names may contain `.`, which is illegal bare).
fn key(name: &str) -> String {
    format!("\"{}\"", toml_escape(name))
}

/// Escape a string for a double-quoted TOML basic string: backslash and double
/// quote, so a value (a local path, a constraint) containing them cannot break the
/// generated `pixi.toml`. Paths are the realistic case (esp. `\` on non-POSIX).
/// Borrows unchanged for the common case (no `\`/`"`), allocating only when needed.
fn toml_escape(s: &str) -> std::borrow::Cow<'_, str> {
    if s.contains(['\\', '"']) {
        std::borrow::Cow::Owned(s.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

/// The backend-neutral, structured requirement set for an environment: the union
/// of every gathered `EnvSpec` intersected with the language-support table and
/// user pins, resolved to concrete package requirements. This is the IR between
/// requirement gathering (main.rs) and backend materialization (today: pixi). It
/// replaces passing rendered `pixi.toml` *text* around, so the coherence key and
/// any future backend consume structured data rather than re-parsing a manifest.
#[derive(Debug, Clone)]
pub struct RequirementSet {
    /// conda platform string ("linux-64" | "osx-arm64" | ...).
    pub platform: String,
    pub channels: Vec<String>,
    /// conda `[dependencies]`: package -> (version match-spec, optional channel),
    /// sorted. A `Some` channel is a non-conda-forge subordinate channel and
    /// lowers to a pixi inline table; `None` is conda-forge (flat form).
    pub conda: BTreeMap<String, (String, Option<String>)>,
    /// pypi `[pypi-dependencies]`: package -> requirement (version or local path),
    /// sorted.
    pub pypi: BTreeMap<String, PypiReq>,
}

/// The default conda channel list for morloc environments (one policy home for
/// both the manager and the in-env agent).
pub fn default_channels() -> Vec<String> {
    vec![CONDA_FORGE.to_string()]
}

/// Resolve gathered specs + morloc's language-support table into a structured
/// `RequirementSet` (aggregate/clamp/inject, bucketed into conda and pypi). The
/// morloc version is not carried here -- it lives on `ResolvedRequirements`
/// alongside this IR, where the coherence key reads it.
pub fn resolve_requirements(input: &PixiManifestInput) -> Result<RequirementSet> {
    let (conda, pypi) = aggregate(input.specs, input.lang_support)?;
    Ok(RequirementSet {
        platform: input.platform.to_string(),
        channels: input.channels.to_vec(),
        conda,
        pypi,
    })
}

/// The single entry point that turns gathered specs + language support + user conda
/// extras into a `RequirementSet`: `resolve_requirements` then `add_conda_specs`. The
/// manager (`build_env_requirements`) and the in-env agent (`EnvContext`) BOTH call
/// this, so they cannot diverge on how the declared world is built -- the two-writer
/// drift that caused the byte-identity bugs.
pub fn build_requirement_set(
    input: &PixiManifestInput,
    conda_extras: &[String],
) -> Result<RequirementSet> {
    let mut req = resolve_requirements(input)?;
    req.add_conda_specs(conda_extras)?;
    Ok(req)
}

/// A stable digest of the SEMANTIC declared world -- the sorted conda/pypi maps,
/// platform, and channels. The env name is not part of the world and never enters
/// the digest. Two `RequirementSet`s that request the same packages/platform/
/// channels produce the same digest regardless of env name, whitespace, or
/// constraint atom order (each
/// constraint is canonicalized). This replaces the rendered-`pixi.toml`-TEXT compare
/// that coupled the manager and agent by byte-identity; comparing digests instead
/// makes the workspace name and formatting irrelevant. The digest is the canonical
/// serialization itself (small; equality is a string compare), not a hash, so it is
/// deterministic across mim versions.
pub fn requirement_digest(req: &RequirementSet) -> String {
    let mut s = String::new();
    s.push_str("platform:");
    s.push_str(&req.platform);
    s.push('\n');
    s.push_str("channels:");
    s.push_str(&req.channels.join(","));
    s.push('\n');
    s.push_str("[conda]\n");
    for (name, (constraint, channel)) in &req.conda {
        s.push_str(name);
        s.push('=');
        s.push_str(&canonical_constraint(constraint));
        if let Some(ch) = channel {
            s.push('@');
            s.push_str(ch);
        }
        s.push('\n');
    }
    s.push_str("[pypi]\n");
    for (name, req) in &req.pypi {
        s.push_str(name);
        match req {
            PypiReq::Version(c) => {
                s.push('=');
                s.push_str(&canonical_constraint(c));
            }
            PypiReq::Local { path, editable } => {
                s.push_str("=path:");
                s.push_str(path);
                if *editable {
                    s.push_str(":editable");
                }
            }
        }
        s.push('\n');
    }
    s
}

/// Render the pixi manifest text from a resolved `RequirementSet`. Deterministic
/// (the dependency maps are sorted). This is the pixi *lowering* of the IR.
pub fn render_manifest(req: &RequirementSet) -> String {
    // Workspace channels: the base channels (conda-forge, always first) followed
    // by every new per-dep channel. pixi/rattler honor a per-dep channel ONLY if
    // it is also a declared workspace channel, so this union is required, not
    // cosmetic. Per-dep channels are never conda-forge (`resolveChannel` strips
    // it), so conda-forge stays at the front from `req.channels`.
    let mut channel_list: Vec<&str> = req.channels.iter().map(String::as_str).collect();
    for ch in req.conda.values().filter_map(|(_, c)| c.as_deref()) {
        if !channel_list.contains(&ch) {
            channel_list.push(ch);
        }
    }
    let channels = channel_list
        .iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ");

    let mut out = String::new();
    out.push_str("[workspace]\n");
    // The pixi workspace name is a FIXED constant, never the env name. It is
    // cosmetic to the solve, but the manager and agent derive the env name from
    // different sources (the real name vs the basename of MORLOC_STATE =
    // "morloc-state" in a container), so rendering the name from it made the two
    // manifests diverge. The coherence key is now `requirement_digest` (which never
    // reads a name), so nothing depends on this line; a render-invariant constant
    // keeps it that way.
    out.push_str(&format!("name = \"{WORKSPACE_NAME}\"\n"));
    out.push_str(&format!("channels = [{channels}]\n"));
    out.push_str(&format!("platforms = [\"{}\"]\n", req.platform));

    out.push_str("\n[dependencies]\n");
    for (name, (constraint, channel)) in &req.conda {
        // Canonicalize at render so the text is independent of merge history (see
        // `canonical_constraint`); the stored map value may be verbatim.
        let constraint = canonical_constraint(constraint);
        match channel {
            // A non-conda-forge channel lowers to a pixi inline table so the dep
            // is pinned to that channel; conda-forge (None) keeps the flat form.
            Some(ch) => out.push_str(&format!(
                "{} = {{ version = \"{}\", channel = \"{}\" }}\n",
                key(name),
                toml_escape(&constraint),
                toml_escape(ch)
            )),
            None => out.push_str(&format!("{} = \"{}\"\n", key(name), toml_escape(&constraint))),
        }
    }

    if !req.pypi.is_empty() {
        out.push_str("\n[pypi-dependencies]\n");
        for (name, req) in &req.pypi {
            match req {
                PypiReq::Version(constraint) => out.push_str(&format!(
                    "{} = \"{}\"\n",
                    key(name),
                    toml_escape(&canonical_constraint(constraint))
                )),
                // A local dep lowers to a uv path source; `editable` keeps the
                // source live in interactive contexts (serve/freeze pass false).
                PypiReq::Local { path, editable } => out.push_str(&format!(
                    "{} = {{ path = \"{}\", editable = {} }}\n",
                    key(name),
                    toml_escape(path),
                    editable
                )),
            }
        }
    }

    out
}

// ======================================================================
// Solve driver (shells out to a pinned pixi binary)
// ======================================================================

/// Write the rendered manifest to `<env_dir>/pixi.toml`.
pub fn write_manifest(env_dir: &Path, manifest: &str) -> Result<()> {
    std::fs::create_dir_all(env_dir)
        .map_err(|e| DepsError::Env(format!("cannot create {}: {e}", env_dir.display())))?;
    let path = env_dir.join("pixi.toml");
    std::fs::write(&path, manifest)
        .map_err(|e| DepsError::Env(format!("cannot write {}: {e}", path.display())))
}

/// Solve + install the manifest in `env_dir` using `pixi_bin`. This is phase 2
/// of the impurity gate: an unresolvable package (one conda-forge cannot
/// provide for this platform) fails here, which is the accurate verdict that a
/// native build is impossible -- the caller escalates to a container.
pub fn solve(
    env_dir: &Path,
    pixi_bin: &Path,
    ssl_cert_file: Option<&Path>,
    fhs: Option<&Path>,
) -> Result<()> {
    let manifest = env_dir.join("pixi.toml");
    // On NixOS the solve runs inside the FHS sandbox: pixi itself is a static
    // binary, but a package's conda post-link script can exec a glibc ELF that
    // needs the loader the sandbox supplies. No cwd/PATH forcing -- the solve does
    // not depend on either.
    let mut cmd = crate::sandbox::command(
        fhs,
        pixi_bin,
        &[OsString::from("install"), OsString::from("--manifest-path"), manifest.clone().into()],
        None,
        None,
    );
    cmd.stdin(Stdio::null());
    apply_cert_env(&mut cmd, ssl_cert_file);
    let status = cmd
        .status()
        .map_err(|e| DepsError::Env(format!("could not run pixi ({}): {e}", pixi_bin.display())))?;
    if !status.success() {
        return Err(DepsError::Env(
            "pixi failed to provision this environment (its output is shown above). If the \
             cause there is a package conda-forge does not offer for this platform, a \
             container backend (--engine podman) can supply host/system dependencies the \
             native backend cannot -- but a sandbox, network, or toolchain error above is a \
             different cause and --engine podman will not fix it."
                .to_string(),
        ));
    }
    Ok(())
}

/// Try to materialize the environment from its EXISTING lock WITHOUT re-solving:
/// `pixi install --locked`. Returns `Ok(true)` when the lock still satisfies the
/// manifest and the prefix is installed from it (zero version drift); `Ok(false)`
/// when pixi exits non-zero -- the lock is stale (`lock file not up-to-date`) or any
/// other failure -- in which case the caller falls back to a bare `solve`, which
/// re-solves AND surfaces any genuine error (network/disk), so a real failure is
/// never masked as a benign re-solve. Output is CAPTURED (not shown): a stale-lock
/// exit is expected and its scary "not up-to-date" message must not alarm the user;
/// the fallback `solve` is the visible step. `Err` only for a spawn failure.
pub fn install_locked(
    env_dir: &Path,
    pixi_bin: &Path,
    ssl_cert_file: Option<&Path>,
    fhs: Option<&Path>,
) -> Result<bool> {
    let manifest = env_dir.join("pixi.toml");
    let mut cmd = crate::sandbox::command(
        fhs,
        pixi_bin,
        &[
            OsString::from("install"),
            OsString::from("--locked"),
            OsString::from("--manifest-path"),
            manifest.into(),
        ],
        None,
        None,
    );
    cmd.stdin(Stdio::null());
    apply_cert_env(&mut cmd, ssl_cert_file);
    let out = cmd
        .output()
        .map_err(|e| DepsError::Env(format!("could not run pixi ({}): {e}", pixi_bin.display())))?;
    Ok(out.status.success())
}

/// Produce the `pixi.lock` for the manifest in `env_dir` without installing on
/// the host. The lock is what a container image reproduces with `pixi install
/// --locked`, so the container's conda world is pinned to the same solve. A
/// failure here is phase 2 of the impurity gate (a package conda cannot provide).
pub fn lock(env_dir: &Path, pixi_bin: &Path, ssl_cert_file: Option<&Path>) -> Result<()> {
    let manifest = env_dir.join("pixi.toml");
    // RUN-4: through the shared builder, which strips a caller's active conda.
    let mut cmd = crate::sandbox::command(
        None,
        pixi_bin,
        &[OsString::from("lock"), OsString::from("--manifest-path"), manifest.into()],
        None,
        None,
    );
    cmd.stdin(Stdio::null());
    apply_cert_env(&mut cmd, ssl_cert_file);
    let status = cmd
        .status()
        .map_err(|e| DepsError::Env(format!("could not run pixi ({}): {e}", pixi_bin.display())))?;
    if !status.success() {
        return Err(DepsError::Env(
            "pixi failed to lock this environment (its output is shown above). One common \
             cause is a package conda-forge does not offer for this platform; a sandbox or \
             network error above is a different cause with a different fix."
                .to_string(),
        ));
    }
    Ok(())
}

/// A package installed in the environment's solved world, read from `pixi.lock`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LockedPackage {
    pub name: String,
    pub version: String,
    /// Provider: "conda" or "pypi".
    pub kind: String,
}

/// The packages recorded in `<pixi_dir>/pixi.lock` for `platform` -- the env's
/// actual solved world, sorted by name. Returns an empty vec if the lock is
/// absent (the environment has not been solved yet).
///
/// The lock references each package only by artifact URL under
/// `environments.<env>.packages.<platform>`, with no separate name/version
/// fields, so both are parsed from the artifact filename.
pub fn locked_packages(pixi_dir: &Path, platform: &str) -> Result<Vec<LockedPackage>> {
    let lock_path = pixi_dir.join("pixi.lock");
    let text = match std::fs::read_to_string(&lock_path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(DepsError::Env(format!(
                "cannot read {}: {e}",
                lock_path.display()
            )))
        }
    };
    parse_locked_packages(&text, platform)
}

#[derive(serde::Deserialize)]
struct Lock {
    #[serde(default)]
    environments: std::collections::BTreeMap<String, LockEnv>,
}

#[derive(serde::Deserialize)]
struct LockEnv {
    #[serde(default)]
    packages: std::collections::BTreeMap<String, Vec<PackageRef>>,
}

#[derive(serde::Deserialize)]
struct PackageRef {
    #[serde(default)]
    conda: Option<String>,
    #[serde(default)]
    pypi: Option<String>,
}

/// Parse pixi.lock text into the sorted package list for `platform`. Prefers the
/// `default` environment and the requested platform, falling back to the sole
/// entry when there is exactly one (so a single-env/single-platform lock always
/// resolves even if names drift).
fn parse_locked_packages(text: &str, platform: &str) -> Result<Vec<LockedPackage>> {
    let lock: Lock = serde_yaml::from_str(text)
        .map_err(|e| DepsError::Env(format!("cannot parse pixi.lock: {e}")))?;
    let env = lock.environments.get("default").or_else(|| {
        (lock.environments.len() == 1).then(|| lock.environments.values().next().unwrap())
    });
    let Some(env) = env else {
        return Ok(Vec::new());
    };
    let refs = env.packages.get(platform).or_else(|| {
        (env.packages.len() == 1).then(|| env.packages.values().next().unwrap())
    });
    let Some(refs) = refs else {
        return Ok(Vec::new());
    };
    let mut pkgs: Vec<LockedPackage> = refs
        .iter()
        .filter_map(|r| {
            if let Some(url) = &r.conda {
                parse_conda_artifact(url)
                    .map(|(name, version)| LockedPackage { name, version, kind: "conda".to_string() })
            } else if let Some(url) = &r.pypi {
                parse_pypi_artifact(url)
                    .map(|(name, version)| LockedPackage { name, version, kind: "pypi".to_string() })
            } else {
                None
            }
        })
        .collect();
    pkgs.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.version.cmp(&b.version)));
    pkgs.dedup();
    Ok(pkgs)
}

/// Parse `name` and `version` from a conda artifact URL. The filename is
/// `<name>-<version>-<build>.conda` (or `.tar.bz2`); split from the RIGHT so a
/// name containing hyphens (e.g. `binutils_impl_linux-64`) stays intact.
fn parse_conda_artifact(url: &str) -> Option<(String, String)> {
    let file = url.rsplit('/').next()?;
    let stem = file
        .strip_suffix(".conda")
        .or_else(|| file.strip_suffix(".tar.bz2"))?;
    let mut it = stem.rsplitn(3, '-');
    let _build = it.next()?;
    let version = it.next()?;
    let name = it.next()?;
    if name.is_empty() || version.is_empty() {
        None
    } else {
        Some((name.to_string(), version.to_string()))
    }
}

/// Parse `name` and `version` from a pypi artifact URL. A wheel filename is
/// `<name>-<version>-...whl` (the distribution name is normalized to contain no
/// hyphen), so split from the LEFT.
fn parse_pypi_artifact(url: &str) -> Option<(String, String)> {
    let file = url.rsplit('/').next()?;
    let stem = file
        .strip_suffix(".whl")
        .or_else(|| file.strip_suffix(".tar.gz"))
        .or_else(|| file.strip_suffix(".zip"))
        .unwrap_or(file);
    let mut it = stem.split('-');
    let name = it.next()?;
    let version = it.next()?;
    if name.is_empty() || version.is_empty() {
        None
    } else {
        Some((name.to_string(), version.to_string()))
    }
}

/// The morloc language whose runtime each recognized conda package provides,
/// paired with that package's resolved version, for the packages present in
/// `locked`. The single source of truth for the runtime-package -> language
/// mapping, so `info` (which formats "<lang> <version>") and `doctor` (which
/// wants just the language set) cannot drift apart.
pub fn runtime_languages(locked: &[LockedPackage]) -> Vec<(&'static str, String)> {
    // (conda package name, morloc language)
    const RUNTIMES: &[(&str, &str)] = &[
        ("python", "python"),
        ("rust", "rust"),
        ("r-base", "r"),
    ];
    RUNTIMES
        .iter()
        .filter_map(|(pkg, lang)| {
            locked
                .iter()
                .find(|p| p.name == *pkg)
                .map(|p| (*lang, p.version.clone()))
        })
        .collect()
}

/// The activation-script directory under a conda prefix, as pixi's shell-hook
/// names it in the lines that source its scripts.
pub const ACTIVATE_D: &str = "etc/conda/activate.d/";

/// Capture the toolchain activation env-map from a solved pixi env. The map is
/// what the native Runner injects before spawning a command, and it must carry
/// EVERY variable the conda activation exports -- PATH + CONDA_PREFIX, and
/// (crucially) `$CC`/`$CXX`/`$AR`/`$RANLIB`/`$STRIP`/... set by conda-forge's
/// `c-compiler`/`cxx-compiler` packages. conda ships the binutils/compilers under
/// target-prefixed names (e.g. `x86_64-conda-linux-gnu-ar`), NOT as a bare
/// `ar`/`gcc` on PATH, so those `$AR`/`$CC` entries are what let cargo/cc-rs find
/// the archiver; dropping them breaks C-dependency builds.
///
/// Those compiler vars are exported by the `$CONDA_PREFIX/etc/conda/activate.d`
/// scripts. pixi's `shell-hook` sources them itself; the capture sources them
/// only when the hook text does not, because a second pass records each
/// variable's first value as its `CONDA_BACKUP_*`, which a later deactivation
/// restores, and appends to the flag variables again. The capture
/// evaluates the hook in a real shell and diffs the resulting environment
/// against the base, keeping only what activation added or changed. Statically
/// parsing the hook text would drop `$AR` and leave native Rust builds failing
/// with `cc-rs: failed to find tool "ar"`.
pub fn capture_activation(
    env_dir: &Path,
    pixi_bin: &Path,
    ssl_cert_file: Option<&Path>,
    fhs: Option<&Path>,
) -> Result<Vec<(String, String)>> {
    capture_activation_with(env_dir, pixi_bin, ssl_cert_file, fhs, false)
}

/// [`capture_activation`] of a prefix that must not change: pixi neither
/// locks nor installs (DEP-10).
pub fn capture_frozen_activation(env_dir: &Path, pixi_bin: &Path) -> Result<Vec<(String, String)>> {
    capture_activation_with(env_dir, pixi_bin, None, None, true)
}

fn capture_activation_with(
    env_dir: &Path,
    pixi_bin: &Path,
    ssl_cert_file: Option<&Path>,
    fhs: Option<&Path>,
    frozen: bool,
) -> Result<Vec<(String, String)>> {
    let manifest = env_dir.join("pixi.toml");
    const SPLIT: &str = "__MORLOC_ACTIVATION_SPLIT__";
    // NUL-delimited dump of the exported environment via POSIX awk. `env -0` is a
    // GNU extension (absent on macOS/BSD/busybox); awk's ENVIRON is portable and
    // preserves values that span newlines. Running it before and after activation
    // captures the delta.
    const ENV_DUMP: &str = "awk 'BEGIN{for(k in ENVIRON) printf \"%s=%s%c\", k, ENVIRON[k], 0}'";
    // Interpolated paths are shell-quoted: a single quote or space in the env
    // path must not break the script or inject commands. shell-hook's stdout is
    // captured into `hook` (not eval'd inline) so it cannot pollute the env dump;
    // its failure aborts with the real error surfaced (no `2>/dev/null`/`|| true`),
    // and CONDA_PREFIX is asserted in-shell rather than assumed. The hook and any
    // activate.d script it or the capture sources write to stderr, so a chatty
    // script cannot corrupt the dump.
    let script = format!(
        "{dump}\n\
         printf '%s\\0' {split}\n\
         hook=$({pixi} shell-hook{frozen} --manifest-path {manifest} --shell bash) || exit 3\n\
         eval \"$hook\" >&2\n\
         [ -n \"$CONDA_PREFIX\" ] || exit 4\n\
         case \"$hook\" in\n\
           *{activate_d}*) ;;\n\
           *) for f in \"$CONDA_PREFIX/{activate_d}\"*.sh; do [ -r \"$f\" ] && . \"$f\" >&2; done ;;\n\
         esac\n\
         {dump}",
        dump = ENV_DUMP,
        activate_d = ACTIVATE_D,
        split = sh_quote(SPLIT),
        pixi = sh_quote(&pixi_bin.display().to_string()),
        manifest = sh_quote(&manifest.display().to_string()),
        frozen = if frozen { " --frozen --no-install" } else { "" },
    );
    // On NixOS run the whole activation inside the FHS sandbox: sourcing conda's
    // activate.d execs conda ELFs that need the loader the sandbox supplies. The
    // launcher runs `bash -c "<script>"` inside the namespace, so it is a drop-in
    // for `bash`. The base/activated env is therefore captured with the sandbox's
    // FHS PATH -- consistent, because the native Runner also replays inside it.
    let mut cmd = match fhs {
        Some(w) => Command::new(w),
        None => Command::new("bash"),
    };
    cmd.arg("-c").arg(&script).stdin(Stdio::null());
    // Capture this environment's activation ALONE. A conda/pixi environment
    // active in the user's shell would otherwise seed the base environment, and
    // conda's activate.d scripts read what they find there -- appending to
    // $CFLAGS/$LDFLAGS (mixing two conda worlds' include/library paths into
    // every morloc build) and honoring an inherited $CONDA_BUILD_SYSROOT instead
    // of computing this platform's, which on macOS makes the clang activation
    // abort before it exports $CC.
    crate::ambient::scrub(&mut cmd);
    // RUN-6: conda's activations keep a compiler the caller already exported
    // (`CC,${CC:-...}`), so the caller's own $CC would become the environment's.
    crate::ambient::scrub_toolchain(&mut cmd);
    apply_cert_env(&mut cmd, ssl_cert_file);
    let out = cmd
        .output()
        .map_err(|e| DepsError::Env(format!("could not run activation capture: {e}")))?;
    if !out.status.success() {
        return Err(DepsError::Env(format!(
            "activation capture failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let (base_text, activated_text) = stdout
        .split_once(&format!("{SPLIT}\0"))
        .ok_or_else(|| {
            DepsError::Env("activation capture produced no split marker".to_string())
        })?;
    let activated = parse_env0(activated_text);
    if !activated.iter().any(|(k, _)| k == "CONDA_PREFIX") {
        return Err(DepsError::Env(
            "activation produced no CONDA_PREFIX; cannot activate the native toolchain"
                .to_string(),
        ));
    }
    let diagnostics = String::from_utf8_lossy(&out.stderr);
    let mut delta = activation_delta(&parse_env0(base_text), activated);
    require_compiler_vars(&delta, &diagnostics)?;
    require_single_activation(&delta)?;
    normalize_activation(&mut delta);
    require_resolvable_compilers(&delta, &diagnostics)?;
    Ok(delta)
}

/// RUN-6: fail the capture when the activation scripts ran twice. conda's
/// scripts back up a variable before setting it, and the caller's compiler and
/// flag variables were scrubbed, so a backup equal to the variable's own value
/// is what a second pass over the same scripts leaves.
fn require_single_activation(delta: &[(String, String)]) -> Result<()> {
    let doubled = doubled_vars(delta);
    if doubled.is_empty() {
        return Ok(());
    }
    Err(DepsError::Env(format!(
        "the environment's activation scripts ran twice during capture (conda backed up \
         ${} as its own value), so the recorded toolchain would be wrong. This is a \
         mismatch between mim and the pixi it runs; report it with `pixi --version`.",
        doubled.join(", $"),
    )))
}

/// RUN-6: bring a recorded activation to the form mim replays: toolchain
/// variables pinned to the prefix, and none of the bookkeeping that would let
/// a conda in the user's shell treat the environment as one of its own
/// activations. `CONDA_SHLVL` makes conda's next `activate` deactivate the
/// environment (dropping its bin from PATH), and the `CONDA_BACKUP_*` copies
/// are what that deactivation restores. mim never deactivates an environment,
/// so neither has a use. Idempotent; also applied to records read from disk.
pub fn normalize_activation(env: &mut Vec<(String, String)>) {
    env.retain(|(k, _)| k != "CONDA_SHLVL" && !k.starts_with("CONDA_BACKUP_"));
    pin_toolchain_paths(env);
}

/// The variables whose `CONDA_BACKUP_*` copy equals their own value: what a
/// second pass over the same activation scripts leaves.
fn doubled_vars(env: &[(String, String)]) -> Vec<&str> {
    env.iter()
        .filter_map(|(k, v)| {
            let var = k.strip_prefix("CONDA_BACKUP_")?;
            env.iter().any(|(kk, vv)| kk == var && vv == v).then_some(var)
        })
        .collect()
}

/// Whether an activation, before normalization, came from a capture that ran
/// the activation scripts twice. Its other effects (flags appended twice)
/// cannot be undone from the record, so it must be captured again.
pub fn activated_twice(env: &[(String, String)]) -> bool {
    !doubled_vars(env).is_empty()
}

/// RUN-6: rewrite each toolchain variable whose value starts with a bare tool
/// name (`CC=arm64-apple-darwin20.0.0-clang`) to that tool's absolute path in
/// `$CONDA_PREFIX/bin`, keeping any arguments after it. conda names its tools
/// bare and leaves the lookup to `PATH`, so anything that edits `PATH` after
/// activation (a shell startup file, a wrapper) leaves `$CC` naming a tool
/// that no longer resolves. A name with no file under the prefix and a value
/// that is already a path are left as they are. Idempotent.
pub fn pin_toolchain_paths(env: &mut [(String, String)]) {
    let Some(bin) = prefix_bin(env) else {
        return;
    };
    for (key, value) in env.iter_mut() {
        if !is_tool_var(key) {
            continue;
        }
        let trimmed = value.trim_start();
        let (name, rest) = trimmed.split_at(trimmed.find(char::is_whitespace).unwrap_or(trimmed.len()));
        if name.is_empty() || name.contains('/') || name.starts_with('-') {
            continue;
        }
        let tool = bin.join(name);
        if tool.is_file() {
            *value = format!("{}{rest}", tool.display());
        }
    }
}

/// Variables whose value is a program the build runs: the conda compiler and
/// binutils activations (gcc on Linux, clang and cctools on macOS), cargo's
/// per-target linker, and the forms cc-rs reads before the plain name
/// (`TARGET_CC`, `HOST_CC`, `CC_<target>`).
pub(crate) fn is_tool_var(key: &str) -> bool {
    is_tool_name(key) || is_tool_override_var(key)
}

/// A per-target or per-role override of a program or flag variable: cargo's
/// target linker, and cc-rs's `TARGET_CC`, `HOST_CFLAGS`, `CC_<target>`,
/// `CFLAGS_<target>` and `_FOR_BUILD` forms.
pub(crate) fn is_override_var(key: &str) -> bool {
    is_tool_override_var(key)
        || override_base(key).is_some_and(crate::ambient::is_build_flag_var)
}

/// The per-target and per-role forms of a program variable.
pub(crate) fn is_tool_override_var(key: &str) -> bool {
    (key.starts_with("CARGO_TARGET_") && key.ends_with("_LINKER"))
        || override_base(key).is_some_and(is_tool_name)
}

/// The variable a per-target or per-role form overrides (`CC` for
/// `TARGET_CC`, `CC_aarch64-apple-darwin` and `CC_FOR_BUILD`), or `None` for a
/// name that is not such a form.
fn override_base(key: &str) -> Option<&str> {
    let role = key.strip_prefix("TARGET_").or_else(|| key.strip_prefix("HOST_"));
    let k = role.unwrap_or(key);
    let k = k.strip_suffix("_FOR_BUILD").unwrap_or(k);
    let base = k
        .match_indices('_')
        .map(|(i, _)| (&k[..i], &k[i + 1..]))
        .find(|(_, target)| is_triple(target))
        .map_or(k, |(base, _)| base);
    (base != key).then_some(base)
}

/// A target triple as cc-rs spells it in a variable name: lowercase, either
/// joined by `-` (`aarch64-apple-darwin`, `wasm32-wasip1`) or with `-` turned
/// into `_` (`x86_64_unknown_linux_gnu`, at least three parts), where variable
/// names are uppercase.
fn is_triple(s: &str) -> bool {
    s.bytes().any(|b| b.is_ascii_lowercase())
        && !s.bytes().any(|b| b.is_ascii_uppercase())
        && (s.contains('-') || s.split('_').filter(|p| !p.is_empty()).count() >= 3)
}

fn is_tool_name(base: &str) -> bool {
    matches!(
        base,
        "CC" | "CXX" | "CPP" | "FC" | "F77" | "F90" | "GCC" | "GXX" | "CLANG" | "CLANGXX"
            | "OBJC" | "OBJCXX" | "AR" | "AS" | "LD" | "LD_GOLD" | "NM" | "RANLIB" | "STRIP"
            | "OBJCOPY" | "OBJDUMP" | "READELF" | "ADDR2LINE" | "SIZE" | "STRINGS"
            | "CXXFILT" | "ELFEDIT" | "GPROF" | "GCC_AR" | "GCC_NM" | "GCC_RANLIB"
            | "CHECKSYMS" | "INSTALL_NAME_TOOL" | "LIBTOOL" | "LIPO" | "NMEDIT" | "OTOOL"
            | "PAGESTUFF" | "REDO_PREBINDING" | "SEG_ADDR_TABLE" | "SEG_HACK" | "SEGEDIT"
            | "CODESIGN_ALLOCATE"
    )
}

/// `$CONDA_PREFIX/bin` of an activation env-map.
fn prefix_bin(env: &[(String, String)]) -> Option<std::path::PathBuf> {
    env.iter()
        .find(|(k, _)| k == "CONDA_PREFIX")
        .map(|(_, v)| v.trim())
        .filter(|p| !p.is_empty())
        .map(|p| Path::new(p).join("bin"))
}

/// RUN-6: the `$CC`/`$CXX` entries of an activation env-map whose program is not
/// an executable in the environment's prefix.
pub fn compilers_outside_prefix(env: &[(String, String)]) -> Vec<String> {
    let bin = prefix_bin(env);
    env.iter()
        .filter(|(k, _)| k == "CC" || k == "CXX")
        .filter(|(_, v)| {
            !program_candidates(v).any(|tool| {
                let tool = Path::new(tool);
                bin.as_deref().is_some_and(|b| tool.starts_with(b) && is_executable(tool))
            })
        })
        .map(|(k, v)| format!("${k}={v}"))
        .collect()
}

/// RUN-6: fail the capture when `$CC` or `$CXX` is not a program in the
/// environment's prefix. conda's activation sets them without checking that the
/// package carrying the program was installed, and the gap otherwise surfaces
/// as a cc-rs "failed to find tool" in the first build, far from its cause.
fn require_resolvable_compilers(delta: &[(String, String)], diagnostics: &str) -> Result<()> {
    let bin = prefix_bin(delta).unwrap_or_default();
    let missing = compilers_outside_prefix(delta);
    if missing.is_empty() {
        return Ok(());
    }
    let detail = activation_output(diagnostics);
    Err(DepsError::Env(format!(
        "the environment's conda toolchain activation set {}, which is not a program \
         in {}. The solved package that provides the compiler is missing or broken, so \
         nothing can be built in this environment.\n{detail}",
        missing.join(" and "),
        bin.display(),
    )))
}

/// The ways to read a program out of a command-variable value, longest first:
/// the whole value, then each prefix that ends before a space. A pinned path
/// may itself contain spaces, and arguments may follow it.
fn program_candidates(value: &str) -> impl Iterator<Item = &str> {
    let value = value.trim();
    std::iter::once(value).chain(
        value
            .char_indices()
            .rev()
            .filter(|(_, c)| c.is_whitespace())
            .map(move |(i, _)| value[..i].trim_end()),
    )
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Fail the capture when the environment's conda toolchain activation exported
/// no C/C++ compiler. `c-compiler`/`cxx-compiler` are core to every morloc
/// environment and conda ships their binaries under target-prefixed names
/// (`x86_64-conda-linux-gnu-gcc`, `arm64-apple-darwin20.0.0-clang`), never as a
/// bare `gcc` on PATH -- `$CC`/`$CXX` are the only handle on them. Without those
/// the environment cannot build libmorloc, the nexus, or any pool, and the
/// failure otherwise surfaces much later as the compiler resolving a HOST
/// `/usr/bin/gcc` and reporting an incoherent toolchain, which names the wrong
/// cause. conda's activation scripts write their diagnosis to stderr and return
/// non-zero WITHOUT failing the sourcing shell, so that output is the real error
/// and is reproduced here.
fn require_compiler_vars(delta: &[(String, String)], diagnostics: &str) -> Result<()> {
    let missing: Vec<String> = ["CC", "CXX"]
        .into_iter()
        .filter(|k| {
            !delta
                .iter()
                .any(|(key, value)| key == k && !value.trim().is_empty())
        })
        .map(|k| format!("${k}"))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let detail = activation_output(diagnostics);
    Err(DepsError::Env(format!(
        "the environment's conda toolchain activation exported no {}. morloc builds \
         its runtime and every pool with the compiler the environment names there, so \
         the environment is not usable without it.\n{detail}",
        missing.join(" or "),
    )))
}

/// What the activation scripts wrote to stderr, as the closing part of an error.
fn activation_output(diagnostics: &str) -> String {
    let diagnostics = diagnostics.trim();
    if diagnostics.is_empty() {
        "The activation scripts produced no output.".to_string()
    } else {
        format!("Output from the environment's activation scripts:\n{diagnostics}")
    }
}

/// The activation delta: entries the activated environment ADDED or CHANGED
/// relative to the base, so it never pins the caller's unrelated host vars when
/// applied on top of the inherited environ at run time. Pure shell bookkeeping
/// (`_`, `SHLVL`, `PWD`, `OLDPWD`) is dropped. Kept even when identical to the
/// base: the loader/toolchain essentials (`is_forced_keep`) and any var whose
/// value references the conda prefix -- these are conda-set and must survive so a
/// later `run` from a clean shell still has the compiler toolchain.
fn activation_delta(
    base: &[(String, String)],
    activated: Vec<(String, String)>,
) -> Vec<(String, String)> {
    let base_map: BTreeMap<&str, &str> =
        base.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    // The activated conda prefix. Vars whose value references it are conda-set
    // (e.g. CFLAGS=-I$PREFIX/include, CC=$PREFIX/bin/...) and must survive even
    // when identical to the base, otherwise running `update` from an already-
    // activated shell would drop them from the record; `native_run_env` replays
    // that record, so a later `run` from a clean shell would build with no
    // $CC/$AR/$CFLAGS and fail with "failed to find tool ar".
    let prefix = activated
        .iter()
        .find(|(k, _)| k == "CONDA_PREFIX")
        .map(|(_, v)| v.clone())
        .filter(|p| !p.is_empty());
    activated
        .into_iter()
        .filter(|(k, _)| !matches!(k.as_str(), "_" | "SHLVL" | "PWD" | "OLDPWD"))
        .filter(|(k, v)| {
            is_forced_keep(k)
                || prefix.as_deref().map(|p| v.contains(p)).unwrap_or(false)
                || base_map.get(k.as_str()) != Some(&v.as_str())
        })
        .collect()
}

/// Env vars that must survive the activation delta even when identical to the
/// base: the loader essentials (`PATH`/`CONDA_PREFIX`, which downstream steps
/// like `prepend_to_path` require) and the conda compiler/binutils vars that
/// cargo/cc-rs and the C++ pools need (dropping any of these reintroduces the
/// "failed to find tool ar" class of build failure). Conda vars whose VALUE
/// points into the prefix are kept separately (see `activation_delta`), so this
/// list only needs the ones that can be bare names (e.g. `AR`).
fn is_forced_keep(key: &str) -> bool {
    matches!(
        key,
        "PATH" | "CONDA_PREFIX"
            | "CC" | "CXX" | "CPP" | "AR" | "AS" | "LD" | "NM" | "RANLIB"
            | "STRIP" | "OBJCOPY" | "OBJDUMP" | "READELF" | "ADDR2LINE"
            | "CFLAGS" | "CXXFLAGS" | "CPPFLAGS" | "LDFLAGS"
            | "DEBUG_CFLAGS" | "DEBUG_CXXFLAGS" | "CMAKE_ARGS"
            | "CMAKE_PREFIX_PATH" | "PKG_CONFIG_PATH" | "CONDA_BUILD_SYSROOT"
            | "HOST" | "BUILD"
    )
}

/// Parse a NUL-terminated environment dump into a `KEY=VALUE` map. Entries
/// without a `=` or with an empty key are ignored; values may contain `=` and
/// newlines (they are preserved by the NUL delimiter).
pub fn parse_env0(dump: &str) -> Vec<(String, String)> {
    dump.split('\0')
        .filter(|e| !e.is_empty())
        .filter_map(|entry| {
            let (k, v) = entry.split_once('=')?;
            if k.is_empty() {
                None
            } else {
                Some((k.to_string(), v.to_string()))
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_conda_matchspec_separates_name_and_constraint() {
        assert_eq!(split_conda_matchspec("jq"), ("jq", "*"));
        assert_eq!(split_conda_matchspec("  ripgrep  "), ("ripgrep", "*"));
        assert_eq!(split_conda_matchspec("hyperfine>=1.18"), ("hyperfine", ">=1.18"));
        // conda's AND-comma stays in the constraint VALUE, never split off.
        assert_eq!(split_conda_matchspec("numpy>=1.22,<3"), ("numpy", ">=1.22,<3"));
        // space-separated form.
        assert_eq!(split_conda_matchspec("numpy 1.22"), ("numpy", "1.22"));
    }

    #[test]
    fn add_conda_spec_renders_as_name_keyed_dependency() {
        let mut req = RequirementSet {
            platform: "linux-64".into(),
            channels: default_channels(),
            conda: BTreeMap::new(),
            pypi: BTreeMap::new(),
        };
        req.add_conda_spec("hyperfine>=1.18").unwrap();
        // Rendered as `hyperfine = ">=1.18"`, NOT a malformed `"hyperfine>=1.18"` key.
        assert_eq!(req.conda.get("hyperfine"), Some(&(">=1.18".to_string(), None)));
        assert!(!req.conda.contains_key("hyperfine>=1.18"));
        let toml = render_manifest(&req);
        assert!(toml.contains("\"hyperfine\" = \">=1.18\""), "got:\n{toml}");
        // A user pin of an already-present package intersects, not duplicates.
        req.add_conda_spec("hyperfine<2").unwrap();
        assert_eq!(req.conda.len(), 1);
        assert!(!req.conda.contains_key("hyperfine<2"));
        // A name-less spec is rejected, not silently turned into a garbage key.
        assert!(req.add_conda_spec(">=3").is_err());
    }

    fn sample_spec() -> EnvSpec {
        const SAMPLE: &str = r#"{"envspec_version":2,"morloc_version":"0.98.2","languages":[{"lang":"py","constraint":">=3.10"},{"lang":"cpp","std":"c++20"},{"lang":"rust"}],"packages":{"cpp":[{"name":"opencv","constraint":">=4.8","source":"conda"}],"py":[{"name":"numpy","constraint":">=2,<3","source":"conda"},{"name":"requests","constraint":"*","source":"pypi"}],"rust":[{"name":"ndarray","constraint":"0.16","source":"crates"}]},"system":[{"name":"blas","provider":"unspecified"}],"modules":[]}"#;
        EnvSpec::from_json(SAMPLE).unwrap()
    }

    fn sample_support() -> crate::langsupport::LangSupport {
        const SUPPORT: &str = r#"{"morloc_version":"0.98.2",
          "toolchain":[{"package":"c-compiler","constraint":"*","phase":"build","optional":false},
                       {"package":"rust","constraint":"*","phase":"build","optional":false}],
          "languages":{
            "py":{"runtime":{"package":"python","version":">=3.10,<3.14","default":"3.12"},
                  "requires":[{"package":"numpy","constraint":">=1.22,<3","phase":"both","optional":false},
                              {"package":"setuptools","constraint":"*","phase":"build","optional":false},
                              {"package":"pyarrow","constraint":"*","phase":"runtime","optional":true}]},
            "cpp":{"runtime":null,"requires":[{"package":"cxx-compiler","constraint":"*","phase":"build","optional":false}]},
            "r":{"runtime":{"package":"r-base","version":">=4.2,<4.6","default":"4.4"},
                 "requires":[{"package":"r-bit64","constraint":"*","phase":"runtime","optional":false}]},
            "rust":{"runtime":{"package":"rust","version":"*"},"requires":[]}
          }}"#;
        crate::langsupport::LangSupport::from_json(SUPPORT).unwrap()
    }

    #[test]
    fn renders_expected_manifest() {
        let spec = sample_spec();
        let support = sample_support();
        let channels = vec!["conda-forge".to_string()];
        let input = PixiManifestInput {
            platform: "linux-64",
            channels: &channels,
            specs: std::slice::from_ref(&spec),
            lang_support: &support,
        };
        let req = resolve_requirements(&input).unwrap();
        let got = render_manifest(&req);
        // The table injects the core toolchain (c-compiler, rust); clamps python
        // to morloc's supported range intersected with the author's >=3.10; and
        // injects the non-optional py binder deps numpy + setuptools (pyarrow is
        // optional -> omitted). The program's own numpy>=2,<3 merges with the
        // injected numpy>=1.22,<3. cxx-compiler comes from the cpp entry.
        let expected = "\
[workspace]
name = \"morloc-env\"
channels = [\"conda-forge\"]
platforms = [\"linux-64\"]

[dependencies]
\"blas\" = \"*\"
\"c-compiler\" = \"*\"
\"cxx-compiler\" = \"*\"
\"numpy\" = \"<3,>=1.22,>=2\"
\"opencv\" = \">=4.8\"
\"python\" = \"<3.14,>=3.10\"
\"rust\" = \"*\"
\"setuptools\" = \"*\"

[pypi-dependencies]
\"requests\" = \"*\"
";
        assert_eq!(got, expected);
    }

    #[test]
    fn rust_packages_are_excluded_but_toolchain_kept() {
        let spec = sample_spec();
        let support = sample_support();
        let (conda, pypi) = aggregate(std::slice::from_ref(&spec), &support).unwrap();
        // ndarray (a rust crate) must not leak into the conda/pypi manifest...
        assert!(!conda.contains_key("ndarray"));
        assert!(!pypi.contains_key("ndarray"));
        // ...but the rust toolchain is present.
        assert!(conda.contains_key("rust"));
    }

    #[test]
    fn toml_escape_handles_quotes_and_backslashes() {
        assert_eq!(&*toml_escape(r#"/a/b"c\d"#), r#"/a/b\"c\\d"#);
        assert!(matches!(toml_escape("plain/path"), std::borrow::Cow::Borrowed(_)));
    }

    #[test]
    fn render_escapes_local_path_backslash() {
        // A local path containing a backslash must be escaped so pixi.toml parses.
        const S: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"py"}],"packages":{"py":[{"name":"mylib","source":"local","path":"/a/b\\d","editable":false}]}}"#;
        let out = render_with(EnvSpec::from_json(S).unwrap());
        assert!(out.contains(r#""mylib" = { path = "/a/b\\d", editable = false }"#), "{out}");
    }

    #[test]
    fn py_local_dep_lowers_to_editable_pypi_path() {
        // A python local dep becomes a uv path entry; a rust local crate is owned
        // by cargo at pool build, so it must NOT appear in the pixi manifest. Paths
        // are already absolute here (`mim sync` resolves them before this stage).
        const S: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"py"},{"lang":"rust"}],"packages":{"py":[{"name":"mylib","source":"local","path":"/abs/mylib","editable":true}],"rust":[{"name":"mycrate","source":"local","path":"/abs/mycrate","editable":false}]}}"#;
        let out = render_with(EnvSpec::from_json(S).unwrap());
        assert!(
            out.contains("\"mylib\" = { path = \"/abs/mylib\", editable = true }"),
            "expected editable pypi path entry, got:\n{out}"
        );
        // The rust local crate is not a pixi dependency.
        assert!(!out.contains("mycrate"), "rust local crate must not reach pixi:\n{out}");
    }

    #[test]
    fn vendored_dep_lowers_to_manifest_relative_plain_path() {
        // An installed snapshot is referenced relative to pixi.toml's dir, so the
        // lock records it relatively and the same string works on the host, in a
        // container's /env mount, and in a frozen image.
        const S: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"py"}],"packages":{"py":[{"name":"mylib","source":"vendored","path":"local/mylib/0123456789ab"}]}}"#;
        let out = render_with(EnvSpec::from_json(S).unwrap());
        assert!(
            out.contains("\"mylib\" = { path = \"./local/mylib/0123456789ab\", editable = false }"),
            "{out}"
        );
    }

    #[test]
    fn same_vendored_snapshot_from_two_programs_coalesces() {
        // Two programs vendoring identical content land on the same
        // content-addressed path, which is one requirement, not a conflict.
        const S: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"py"}],"packages":{"py":[{"name":"mylib","source":"vendored","path":"local/mylib/0123456789ab"}]}}"#;
        let a = EnvSpec::from_json(S).unwrap();
        let b = EnvSpec::from_json(S).unwrap();
        let (_, pypi) = aggregate(&[a, b], &sample_support()).unwrap();
        assert_eq!(
            pypi["mylib"],
            PypiReq::Local { path: "./local/mylib/0123456789ab".into(), editable: false }
        );
    }

    #[test]
    fn different_local_sources_for_one_name_conflict() {
        // Two different snapshots (or a snapshot vs a live path) under one
        // distribution name is a genuine conflict; the message names both.
        const A: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"py"}],"packages":{"py":[{"name":"mylib","source":"vendored","path":"local/mylib/aaaaaaaaaaaa"}]}}"#;
        const B: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"py"}],"packages":{"py":[{"name":"mylib","source":"local","path":"/work/mylib","editable":true}]}}"#;
        let a = EnvSpec::from_json(A).unwrap();
        let b = EnvSpec::from_json(B).unwrap();
        let err = aggregate(&[a, b], &sample_support()).unwrap_err().to_string();
        assert!(err.contains("conflicting pypi requirements for 'mylib'"), "{err}");
        assert!(err.contains("./local/mylib/aaaaaaaaaaaa"), "{err}");
        assert!(err.contains("editable path '/work/mylib'"), "{err}");
    }

    #[test]
    fn version_and_local_for_one_name_conflict() {
        const A: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"py"}],"packages":{"py":[{"name":"mylib","source":"pypi","constraint":">=1"}]}}"#;
        const B: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"py"}],"packages":{"py":[{"name":"mylib","source":"vendored","path":"local/mylib/aaaaaaaaaaaa"}]}}"#;
        let a = EnvSpec::from_json(A).unwrap();
        let b = EnvSpec::from_json(B).unwrap();
        assert!(aggregate(&[a, b], &sample_support()).is_err());
    }

    #[test]
    fn r_packages_get_conda_prefix() {
        const R: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"r"}],"packages":{"r":[{"name":"data.table","constraint":"*","source":"conda"}]}}"#;
        let spec = EnvSpec::from_json(R).unwrap();
        let support = sample_support();
        let (conda, _) = aggregate(std::slice::from_ref(&spec), &support).unwrap();
        assert!(conda.contains_key("r-data.table"));
        assert!(conda.contains_key("r-base"));
    }

    fn render_with(spec: EnvSpec) -> String {
        let support = sample_support();
        let channels = default_channels();
        let input = PixiManifestInput {
            platform: "linux-64",
            channels: &channels,
            specs: std::slice::from_ref(&spec),
            lang_support: &support,
        };
        render_manifest(&resolve_requirements(&input).unwrap())
    }

    #[test]
    fn bioconda_channel_renders_inline_table_and_workspace_union() {
        // A conda dep on bioconda lowers to a pixi inline table AND adds bioconda
        // to the workspace channels (conda-forge stays first).
        const S: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"py"}],"packages":{"py":[{"name":"samtools","constraint":"*","source":"conda","channel":"bioconda"}]}}"#;
        let manifest = render_with(EnvSpec::from_json(S).unwrap());
        assert!(manifest.contains("channels = [\"conda-forge\", \"bioconda\"]"), "{manifest}");
        assert!(
            manifest.contains("\"samtools\" = { version = \"*\", channel = \"bioconda\" }"),
            "{manifest}"
        );
    }

    #[test]
    fn conda_forge_dep_stays_flat_and_channel_list_unchanged() {
        // A conda-forge dep (no channel on the wire) keeps the flat form and does
        // not perturb the workspace channel list -- byte-identical to pre-channel.
        const S: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"py"}],"packages":{"py":[{"name":"numpy","constraint":">=2","source":"conda"}]}}"#;
        let manifest = render_with(EnvSpec::from_json(S).unwrap());
        assert!(manifest.contains("channels = [\"conda-forge\"]"), "{manifest}");
        // flat form (`= "`), not an inline table (`= {`), and no channel key.
        assert!(manifest.contains("\"numpy\" = \""), "{manifest}");
        assert!(!manifest.contains("channel ="), "{manifest}");
    }

    #[test]
    fn tools_are_solved_as_conda_packages_from_their_channel() {
        const S: &str = r#"{"envspec_version":3,"morloc_version":"0","languages":[{"lang":"rust"}],"packages":{},"tools":[{"name":"star","constraint":"2.7.11b","source":"conda","channel":"bioconda"},{"name":"pigz","constraint":"*","source":"conda"}]}"#;
        let manifest = render_with(EnvSpec::from_json(S).unwrap());
        assert!(manifest.contains("channels = [\"conda-forge\", \"bioconda\"]"), "{manifest}");
        assert!(
            manifest.contains("\"star\" = { version = \"2.7.11b\", channel = \"bioconda\" }"),
            "{manifest}"
        );
        assert!(manifest.contains("\"pigz\" = \"*\""), "{manifest}");
    }

    #[test]
    fn a_tool_from_pypi_is_refused() {
        const S: &str = r#"{"envspec_version":3,"morloc_version":"0","tools":[{"name":"x","constraint":"*","source":"pypi"}]}"#;
        let spec = EnvSpec::from_json(S).unwrap();
        assert!(aggregate(&[spec], &sample_support()).is_err());
    }

    #[test]
    fn r_bioconda_name_passes_literally() {
        // An R dep on a non-conda-forge channel is NOT r-prefixed; the author's
        // exact conda name is used and the channel rides through.
        const S: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"r"}],"packages":{"r":[{"name":"bioconductor-deseq2","constraint":"*","source":"conda","channel":"bioconda"}]}}"#;
        let manifest = render_with(EnvSpec::from_json(S).unwrap());
        assert!(
            manifest.contains("\"bioconductor-deseq2\" = { version = \"*\", channel = \"bioconda\" }"),
            "{manifest}"
        );
        assert!(!manifest.contains("r-bioconductor"), "{manifest}");
    }

    #[test]
    fn conflicting_channels_across_specs_error() {
        // Two programs drawing the same conda package from different channels is a
        // hard conflict (a channel is a provenance choice, not intersectable).
        const A: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"py"}],"packages":{"py":[{"name":"pkg","constraint":"*","source":"conda","channel":"bioconda"}]}}"#;
        const B: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"py"}],"packages":{"py":[{"name":"pkg","constraint":"*","source":"conda","channel":"custom"}]}}"#;
        let specs = vec![EnvSpec::from_json(A).unwrap(), EnvSpec::from_json(B).unwrap()];
        let r = aggregate(&specs, &sample_support());
        assert!(r.is_err());
    }

    #[test]
    fn explicit_channel_beats_omitted_default() {
        // The same package with an explicit channel in one spec and no channel in
        // another coalesces to the explicit channel (no conflict).
        const A: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"py"}],"packages":{"py":[{"name":"pkg","constraint":"*","source":"conda","channel":"bioconda"}]}}"#;
        const B: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"py"}],"packages":{"py":[{"name":"pkg","constraint":">=1","source":"conda"}]}}"#;
        let specs = vec![EnvSpec::from_json(A).unwrap(), EnvSpec::from_json(B).unwrap()];
        let (conda, _) = aggregate(&specs, &sample_support()).unwrap();
        // constraint `*` yields to the real `>=1`; the explicit bioconda channel
        // survives the omitted (conda-forge) default.
        assert_eq!(conda.get("pkg"), Some(&(">=1".to_string(), Some("bioconda".to_string()))));
    }

    #[test]
    fn table_clamps_runtime_and_injects_binder_deps() {
        // A python program with a permissive author floor gets morloc's supported
        // range added (clamp) plus the non-optional binder deps; optional deps
        // (pyarrow) are omitted; the core toolchain is always present.
        const PY: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"py","constraint":">=3.11"}]}"#;
        let spec = EnvSpec::from_json(PY).unwrap();
        let (conda, _) = aggregate(std::slice::from_ref(&spec), &sample_support()).unwrap();
        // clamp: author >=3.11 intersected with morloc's >=3.10,<3.14, canonicalized
        assert_eq!(conda.get("python").map(|(c, _)| c.as_str()), Some(">=3.11,<3.14"));
        // injected non-optional binder deps
        assert_eq!(conda.get("numpy").map(|(c, _)| c.as_str()), Some(">=1.22,<3"));
        assert!(conda.contains_key("setuptools"));
        // optional pyarrow is NOT injected
        assert!(!conda.contains_key("pyarrow"));
        // core toolchain is always present
        assert!(conda.contains_key("c-compiler"));
        assert!(conda.contains_key("rust"));
    }

    #[test]
    fn contradictory_runtime_clamp_errors_legibly() {
        // An abi-lock pin outside morloc's supported window (python pinned to 3.14
        // while the table caps at <3.14) enters the solve as a second py language
        // spec. Its intersection with the window is empty; aggregate must reject it
        // with morloc's own message pointing at `mim update`, NOT hand pixi a
        // contradictory `>=3.10,<3.14,>=3.14,<3.15` match-spec.
        const PROG: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"py"}]}"#;
        const ABILOCK: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"py","constraint":">=3.14,<3.15"}]}"#;
        let specs = vec![EnvSpec::from_json(PROG).unwrap(), EnvSpec::from_json(ABILOCK).unwrap()];
        let err = aggregate(&specs, &sample_support()).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("mim update"), "message should guide re-provisioning: {msg}");
        assert!(msg.contains("py"), "message should name the language: {msg}");
    }

    #[test]
    fn unknown_language_is_a_coverage_error() {
        // A program requiring a language the support table does not describe (and
        // with no built-in toolchain fallback) fails closed, rather than silently
        // omitting its toolchain and under-provisioning the environment.
        const S: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"cobol"}]}"#;
        let spec = EnvSpec::from_json(S).unwrap();
        let r = aggregate(std::slice::from_ref(&spec), &sample_support());
        assert!(r.is_err());
    }

    #[test]
    fn unprovisionable_source_fails_closed() {
        // A package source this build cannot lower (cran/bioconductor) returns an
        // actionable error, never a panic.
        const S: &str = r#"{"envspec_version":2,"morloc_version":"0","languages":[{"lang":"r"}],"packages":{"r":[{"name":"DESeq2","constraint":"*","source":"bioconductor"}]}}"#;
        let spec = EnvSpec::from_json(S).unwrap();
        let r = aggregate(std::slice::from_ref(&spec), &sample_support());
        assert!(r.is_err());
    }

    #[test]
    fn constraints_merge_across_specs() {
        // A real intersection is canonicalized (atoms sorted), so the result is
        // independent of which side (or which merge order) contributed each atom.
        assert_eq!(merge_constraint(">=2", "<3"), "<3,>=2");
        assert_eq!(merge_constraint("<3", ">=2"), "<3,>=2");
        // `*` (any) and identical sides are returned verbatim, preserving the
        // author-written order of a single-contribution constraint.
        assert_eq!(merge_constraint("*", ">=1"), ">=1");
        assert_eq!(merge_constraint(">=1", "*"), ">=1");
        assert_eq!(merge_constraint(">=3.10,<3.14", ">=3.10,<3.14"), ">=3.10,<3.14");
        // A subset merge collapses to the same canonical set.
        assert_eq!(merge_constraint(">=2,<3", ">=2"), "<3,>=2");
    }

    #[test]
    fn merge_constraint_is_order_independent() {
        // The whole point of canonicalization: the same result regardless of the
        // order the atoms are contributed in (this is what keeps the manager's and
        // the in-env agent's requirement digests equal instead of re-solving).
        let a = merge_constraint(">=1.20", ">=1.22,<3");
        let b = merge_constraint(">=1.22,<3", ">=1.20");
        assert_eq!(a, b);
        assert_eq!(a, "<3,>=1.20,>=1.22");
    }

    #[test]
    fn render_canonicalizes_regardless_of_stored_order() {
        // A constraint stored verbatim (a single spec's contribution) and the same
        // atoms in a different order (from a merge) must RENDER identically -- the
        // order-independence the manager/agent coherence digest depends on, even
        // though the stored map value is not canonicalized on insert.
        let mk = |c: &str| {
            let mut conda = BTreeMap::new();
            conda.insert("numpy".to_string(), (c.to_string(), None));
            RequirementSet {
                platform: "linux-64".into(),
                channels: default_channels(),
                conda,
                pypi: BTreeMap::new(),
            }
        };
        assert_eq!(render_manifest(&mk(">=1,<2")), render_manifest(&mk("<2,>=1")));
        assert!(render_manifest(&mk(">=1,<2")).contains("\"numpy\" = \"<2,>=1\""));
    }

    #[test]
    fn render_uses_the_fixed_workspace_name() {
        // The manager and agent derive the env name differently (the real name vs
        // the basename of MORLOC_STATE = "morloc-state" in a container), so the
        // rendered `name =` line is a FIXED constant, never the env name -- otherwise
        // the two manifests diverge and the caches take a spurious re-solve.
        let req = RequirementSet {
            platform: "linux-64".into(),
            channels: default_channels(),
            conda: BTreeMap::new(),
            pypi: BTreeMap::new(),
        };
        assert!(render_manifest(&req).contains("name = \"morloc-env\"\n"));
    }

    #[test]
    fn requirement_digest_tracks_the_world() {
        let mk = |constraint: &str| {
            let mut conda = BTreeMap::new();
            conda.insert("numpy".to_string(), (constraint.to_string(), None));
            RequirementSet {
                platform: "linux-64".into(),
                channels: default_channels(),
                conda,
                pypi: BTreeMap::new(),
            }
        };
        // atom order is canonicalized -> order-independent.
        assert_eq!(
            requirement_digest(&mk(">=1,<2")),
            requirement_digest(&mk("<2,>=1"))
        );
        // a changed constraint changes the digest (a real world change re-solves).
        assert_ne!(requirement_digest(&mk(">=1")), requirement_digest(&mk(">=2")));
    }

    #[test]
    fn merge_constraint_distributes_over_or() {
        // `,` binds tighter than `|` in a conda match-spec, so intersecting an
        // OR-spec with a constraint must DISTRIBUTE (a|b) AND c -> (a,c)|(b,c),
        // not comma-join into the mis-parsed `a|b,c` (= a OR (b AND c)).
        assert_eq!(merge_constraint(">=1|>=2", "<3"), "<3,>=1|<3,>=2");
        // OR is commutative: the alternatives sort into a canonical order.
        assert_eq!(merge_constraint(">=2|>=1", "<3"), "<3,>=1|<3,>=2");
        // Intersecting two OR-specs is the full cross product.
        assert_eq!(merge_constraint("a|b", "c|d"), "a,c|a,d|b,c|b,d");
    }

    #[test]
    fn conda_artifact_name_version_split_from_right() {
        // A name with an internal hyphen must survive the split.
        assert_eq!(
            parse_conda_artifact("https://conda.anaconda.org/conda-forge/linux-64/binutils_impl_linux-64-2.46.1-default_hfdba357_102.conda"),
            Some(("binutils_impl_linux-64".to_string(), "2.46.1".to_string()))
        );
        assert_eq!(
            parse_conda_artifact("https://conda.anaconda.org/conda-forge/linux-64/python-3.12.4-hab00c5b_0_cpython.conda"),
            Some(("python".to_string(), "3.12.4".to_string()))
        );
        // Legacy .tar.bz2 artifacts parse the same way.
        assert_eq!(
            parse_conda_artifact("https://conda.anaconda.org/conda-forge/noarch/wheel-0.48.0-pyhd8ed1ab_0.tar.bz2"),
            Some(("wheel".to_string(), "0.48.0".to_string()))
        );
    }

    #[test]
    fn pypi_artifact_name_version_split_from_left() {
        assert_eq!(
            parse_pypi_artifact("https://files.pythonhosted.org/packages/aa/numpy-2.1.3-cp312-cp312-manylinux_2_17_x86_64.whl"),
            Some(("numpy".to_string(), "2.1.3".to_string()))
        );
        assert_eq!(
            parse_pypi_artifact("https://files.pythonhosted.org/packages/bb/some_pkg-1.4.2.tar.gz"),
            Some(("some_pkg".to_string(), "1.4.2".to_string()))
        );
    }

    #[test]
    fn locked_packages_reads_env_platform_section() {
        let lock = "\
version: 7
environments:
  default:
    channels:
    - url: https://conda.anaconda.org/conda-forge/
    packages:
      linux-64:
      - conda: https://conda.anaconda.org/conda-forge/linux-64/python-3.12.4-hab00c5b_0_cpython.conda
      - conda: https://conda.anaconda.org/conda-forge/linux-64/binutils_impl_linux-64-2.46.1-default_hfdba357_102.conda
      - pypi: https://files.pythonhosted.org/packages/aa/numpy-2.1.3-cp312-cp312-manylinux_2_17_x86_64.whl
packages:
- conda: https://conda.anaconda.org/conda-forge/linux-64/python-3.12.4-hab00c5b_0_cpython.conda
  size: 1
";
        let pkgs = parse_locked_packages(lock, "linux-64").unwrap();
        // sorted by name: binutils_impl_linux-64, numpy, python
        assert_eq!(pkgs.len(), 3);
        assert_eq!(pkgs[0].name, "binutils_impl_linux-64");
        assert_eq!(pkgs[0].version, "2.46.1");
        assert_eq!(pkgs[0].kind, "conda");
        assert_eq!(pkgs[1].name, "numpy");
        assert_eq!(pkgs[1].kind, "pypi");
        assert_eq!(pkgs[2].name, "python");
        assert_eq!(pkgs[2].version, "3.12.4");
    }

    #[test]
    fn locked_packages_falls_back_to_sole_platform() {
        // Requested platform absent, but exactly one platform present -> use it.
        let lock = "\
environments:
  default:
    packages:
      osx-arm64:
      - conda: https://conda.anaconda.org/conda-forge/osx-arm64/python-3.11.9-h0_0.conda
";
        let pkgs = parse_locked_packages(lock, "linux-64").unwrap();
        assert_eq!(pkgs.len(), 1);
        assert_eq!(pkgs[0].name, "python");
        assert_eq!(pkgs[0].version, "3.11.9");
    }

    #[test]
    fn runtime_languages_maps_present_packages() {
        let pkgs = vec![
            LockedPackage { name: "python".into(), version: "3.12.4".into(), kind: "conda".into() },
            LockedPackage { name: "rust".into(), version: "1.83.0".into(), kind: "conda".into() },
        ];
        assert_eq!(
            runtime_languages(&pkgs),
            vec![("python", "3.12.4".to_string()), ("rust", "1.83.0".to_string())]
        );
        // r-base -> the "r" language label; absent runtimes are omitted.
        let r = vec![LockedPackage { name: "r-base".into(), version: "4.3.1".into(), kind: "conda".into() }];
        assert_eq!(runtime_languages(&r), vec![("r", "4.3.1".to_string())]);
    }

    fn find_pixi() -> std::path::PathBuf {
        let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
        let local = home.join(".pixi/bin/pixi");
        if local.exists() {
            local
        } else {
            std::path::PathBuf::from("pixi")
        }
    }

    #[test]
    fn parse_env0_handles_multiline_and_equals() {
        let dump = "PATH=/a:/b\0AR=x86_64-conda-linux-gnu-ar\0MULTI=line1\nline2\0KV=a=b\0\0";
        let map = parse_env0(dump);
        let get = |k: &str| map.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.as_str());
        assert_eq!(get("PATH"), Some("/a:/b"));
        assert_eq!(get("AR"), Some("x86_64-conda-linux-gnu-ar"));
        // a value may span newlines and may itself contain '='
        assert_eq!(get("MULTI"), Some("line1\nline2"));
        assert_eq!(get("KV"), Some("a=b"));
        // empty entries (trailing NUL) contribute nothing
        assert_eq!(map.len(), 4);
    }

    #[test]
    fn activation_delta_keeps_added_and_changed_drops_noise() {
        let base = vec![
            ("PATH".to_string(), "/usr/bin".to_string()),
            ("HOME".to_string(), "/home/u".to_string()),
            ("SHLVL".to_string(), "1".to_string()),
        ];
        let activated = vec![
            // changed: conda prepends its bin
            ("PATH".to_string(), "/env/bin:/usr/bin".to_string()),
            // unchanged: dropped
            ("HOME".to_string(), "/home/u".to_string()),
            // added by activate.d: the whole point
            ("AR".to_string(), "x86_64-conda-linux-gnu-ar".to_string()),
            ("CONDA_PREFIX".to_string(), "/env".to_string()),
            // shell bookkeeping that changed: dropped
            ("SHLVL".to_string(), "2".to_string()),
        ];
        let delta = activation_delta(&base, activated);
        let has = |k: &str| delta.iter().any(|(kk, _)| kk == k);
        assert!(has("PATH"), "changed PATH kept");
        assert!(has("AR"), "added AR kept");
        assert!(has("CONDA_PREFIX"), "added CONDA_PREFIX kept");
        assert!(!has("HOME"), "unchanged var dropped");
        assert!(!has("SHLVL"), "shell bookkeeping dropped");
    }

    #[test]
    fn activation_delta_keeps_toolchain_vars_equal_to_base() {
        // `update` run from an already-activated shell: the toolchain vars are
        // IDENTICAL in base and activated. They must not be dropped, else a later
        // `run` from a clean shell builds with no compiler and fails.
        let prefix = "/home/u/.local/share/morloc/env/pixi/.pixi/envs/default";
        let base = vec![
            ("CC".to_string(), "x86_64-conda-linux-gnu-cc".to_string()),
            ("AR".to_string(), "x86_64-conda-linux-gnu-ar".to_string()),
            ("CFLAGS".to_string(), format!("-I{prefix}/include")),
            ("PYTHONHASHSEED".to_string(), "0".to_string()),
            ("CONDA_PREFIX".to_string(), prefix.to_string()),
        ];
        let activated = base.clone(); // fully-activated shell: nothing changed
        let delta = activation_delta(&base, activated);
        let has = |k: &str| delta.iter().any(|(kk, _)| kk == k);
        assert!(has("CC"), "CC kept via forced-keep");
        assert!(has("AR"), "AR kept via forced-keep");
        assert!(has("CFLAGS"), "CFLAGS kept (value references the prefix)");
        assert!(has("CONDA_PREFIX"), "CONDA_PREFIX always kept");
        // an unrelated var equal to base and unrelated to the prefix is dropped
        assert!(!has("PYTHONHASHSEED"), "unrelated unchanged var dropped");
    }

    #[test]
    fn capture_requires_a_compiler_and_reports_the_activation_error() {
        let delta = vec![
            ("PATH".to_string(), "/env/bin:/usr/bin".to_string()),
            ("CONDA_PREFIX".to_string(), "/env".to_string()),
        ];
        let err = require_compiler_vars(&delta, "ERROR: the macOS SDK was not found")
            .unwrap_err()
            .to_string();
        assert!(err.contains("$CC or $CXX"), "names both vars: {err}");
        // The activation's own diagnosis is the real cause, so it must reach the
        // user rather than being replaced by a downstream symptom.
        assert!(err.contains("the macOS SDK was not found"), "{err}");
    }

    #[test]
    fn capture_accepts_a_delta_carrying_a_compiler() {
        let delta = vec![
            ("CC".to_string(), "arm64-apple-darwin20.0.0-clang".to_string()),
            ("CXX".to_string(), "arm64-apple-darwin20.0.0-clang++".to_string()),
        ];
        assert!(require_compiler_vars(&delta, "").is_ok());
    }

    #[test]
    fn capture_rejects_an_empty_compiler_var() {
        let delta = vec![
            ("CC".to_string(), "  ".to_string()),
            ("CXX".to_string(), "clang++".to_string()),
        ];
        let err = require_compiler_vars(&delta, "").unwrap_err().to_string();
        assert!(err.contains("$CC"), "{err}");
        assert!(!err.contains("$CXX"), "{err}");
    }

    fn fake_prefix(tools: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("bin")).unwrap();
        for t in tools {
            write_executable(&dir.path().join("bin").join(t), "");
        }
        dir
    }

    fn write_executable(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn toolchain_vars_are_pinned_to_the_prefix() {
        let clang = "arm64-apple-darwin20.0.0-clang";
        let prefix = fake_prefix(&[clang, "arm64-apple-darwin20.0.0-ar"]);
        let p = prefix.path().display().to_string();
        let mut env: Vec<(String, String)> = [
            ("CONDA_PREFIX", p.as_str()),
            ("CC", clang),
            ("CC_FOR_BUILD", clang),
            ("AR", "arm64-apple-darwin20.0.0-ar"),
            ("CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER", clang),
            ("CXX", "arm64-apple-darwin20.0.0-clang++"),
            ("OBJC", "arm64-apple-darwin20.0.0-clang -fobjc-arc"),
            ("LD", "/usr/bin/ld"),
            ("CONDA_BACKUP_CC", clang),
            ("PIXI_PROJECT_NAME", clang),
            ("CFLAGS", "-O2"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        pin_toolchain_paths(&mut env);
        let once = env.clone();
        pin_toolchain_paths(&mut env);
        assert_eq!(env, once, "pinning is idempotent");
        let get = |k: &str| env.iter().find(|(kk, _)| kk == k).unwrap().1.clone();
        let abs = |t: &str| format!("{p}/bin/{t}");
        assert_eq!(get("CC"), abs(clang));
        assert_eq!(get("CC_FOR_BUILD"), abs(clang));
        assert_eq!(get("AR"), abs("arm64-apple-darwin20.0.0-ar"));
        assert_eq!(get("CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER"), abs(clang));
        assert_eq!(get("OBJC"), format!("{} -fobjc-arc", abs(clang)), "arguments kept");
        // No such file under the prefix: the name is not ours to rewrite.
        assert_eq!(get("CXX"), "arm64-apple-darwin20.0.0-clang++");
        assert_eq!(get("LD"), "/usr/bin/ld");
        assert_eq!(get("CONDA_BACKUP_CC"), clang);
        assert_eq!(get("PIXI_PROJECT_NAME"), clang);
        assert_eq!(get("CFLAGS"), "-O2");
    }

    #[test]
    fn toolchain_vars_are_left_alone_without_a_prefix() {
        let mut env = vec![("CC".to_string(), "clang".to_string())];
        pin_toolchain_paths(&mut env);
        assert_eq!(env, vec![("CC".to_string(), "clang".to_string())]);
    }

    /// A prefix with an activation script that counts its own runs and backs up
    /// `$CC` the way conda's do, and a fake pixi whose hook activates the prefix
    /// and, when `hook_sources` is set, sources activate.d itself as pixi does.
    fn fake_activation(tools: &[&str], hook_sources: bool) -> (tempfile::TempDir, tempfile::TempDir) {
        let prefix = fake_prefix(tools);
        let p = prefix.path().display().to_string();
        let activate = prefix.path().join("etc/conda/activate.d");
        std::fs::create_dir_all(&activate).unwrap();
        std::fs::write(
            activate.join("clang.sh"),
            "export RUNS=\"${RUNS:-}x\"\n\
             [ -n \"${CC:-}\" ] && export CONDA_BACKUP_CC=\"$CC\"\n\
             export CC=x-clang\nexport CXX=x-clang++\nexport CONDA_SHLVL=1\n",
        )
        .unwrap();
        let mut hook = format!(
            "#!/bin/sh\necho \"export CONDA_PREFIX='{p}'\"\necho \"export PATH='{p}/bin':\\$PATH\"\n"
        );
        if hook_sources {
            hook.push_str(&format!("echo \". '{p}/etc/conda/activate.d/clang.sh'\"\n"));
        }
        let pixi_dir = tempfile::tempdir().unwrap();
        write_executable(&pixi_dir.path().join("pixi"), &hook);
        (prefix, pixi_dir)
    }

    /// The captured `$CC` must name the compiler without `PATH`: the user's
    /// shell init may drop the prefix's `bin` after mim applies the record.
    #[test]
    fn captured_compiler_resolves_without_path() {
        let (prefix, pixi) = fake_activation(&["x-clang", "x-clang++"], false);
        let p = prefix.path().display().to_string();
        let env_dir = tempfile::tempdir().unwrap();
        let act = capture_activation(env_dir.path(), &pixi.path().join("pixi"), None, None)
            .expect("capture");
        let get = |k: &str| act.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.clone());
        assert_eq!(get("CC"), Some(format!("{p}/bin/x-clang")));
        assert_eq!(get("CXX"), Some(format!("{p}/bin/x-clang++")));
        assert_eq!(get("RUNS"), Some("x".to_string()), "activate.d sourced once");
    }

    /// When the hook sources activate.d, the capture must not source it again,
    /// and the record must carry no conda bookkeeping for a later deactivation
    /// to act on.
    #[test]
    fn capture_activates_once_and_records_no_conda_bookkeeping() {
        let (_prefix, pixi) = fake_activation(&["x-clang", "x-clang++"], true);
        let env_dir = tempfile::tempdir().unwrap();
        let act = capture_activation(env_dir.path(), &pixi.path().join("pixi"), None, None)
            .expect("capture");
        let get = |k: &str| act.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.clone());
        assert_eq!(get("RUNS"), Some("x".to_string()), "activate.d sourced once");
        assert_eq!(get("CONDA_SHLVL"), None);
    }

    #[test]
    fn a_doubled_activation_fails_the_capture() {
        let delta = vec![
            ("CC".to_string(), "/env/bin/x-clang".to_string()),
            ("CONDA_BACKUP_CC".to_string(), "/env/bin/x-clang".to_string()),
        ];
        let err = require_single_activation(&delta).unwrap_err().to_string();
        assert!(err.contains("$CC"), "{err}");
        let single = vec![
            ("JAVA_HOME".to_string(), "/env/lib/jvm".to_string()),
            ("CONDA_BACKUP_JAVA_HOME".to_string(), "/usr/lib/jvm".to_string()),
        ];
        assert!(require_single_activation(&single).is_ok());
    }

    #[test]
    fn capture_fails_when_the_compiler_is_not_installed() {
        let (prefix, pixi) = fake_activation(&["x-clang++"], false);
        let env_dir = tempfile::tempdir().unwrap();
        let err = capture_activation(env_dir.path(), &pixi.path().join("pixi"), None, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("$CC=x-clang"), "{err}");
        assert!(err.contains(&format!("{}/bin", prefix.path().display())), "{err}");
        assert!(!err.contains("$CXX"), "{err}");
    }

    #[test]
    fn recorded_activation_drops_conda_bookkeeping() {
        let mut env = vec![
            ("CONDA_SHLVL".to_string(), "1".to_string()),
            ("CONDA_BACKUP_CC".to_string(), "x-clang".to_string()),
            ("CONDA_BACKUP_CFLAGS".to_string(), "-O2".to_string()),
            ("CONDA_PREFIX".to_string(), "/nowhere".to_string()),
        ];
        normalize_activation(&mut env);
        assert_eq!(env, vec![("CONDA_PREFIX".to_string(), "/nowhere".to_string())]);
    }

    #[test]
    fn a_recorded_host_compiler_is_reported() {
        let prefix = fake_prefix(&["x-clang", "x-clang++"]);
        let p = prefix.path().display().to_string();
        let env = |cc: &str| {
            vec![
                ("CONDA_PREFIX".to_string(), p.clone()),
                ("CC".to_string(), cc.to_string()),
                ("CXX".to_string(), format!("{p}/bin/x-clang++")),
            ]
        };
        assert_eq!(compilers_outside_prefix(&env("gcc")), vec!["$CC=gcc".to_string()]);
        assert_eq!(compilers_outside_prefix(&env("/usr/bin/cc")), vec!["$CC=/usr/bin/cc".to_string()]);
        assert_eq!(
            compilers_outside_prefix(&env(&format!("{p}/bin/missing"))),
            vec![format!("$CC={p}/bin/missing")]
        );
        assert!(compilers_outside_prefix(&env(&format!("{p}/bin/x-clang -m64"))).is_empty());
    }

    #[test]
    fn a_pinned_compiler_under_a_spaced_prefix_is_in_the_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path().join("a b");
        std::fs::create_dir_all(prefix.join("bin")).unwrap();
        write_executable(&prefix.join("bin/x-clang"), "");
        let p = prefix.display().to_string();
        for cc in [format!("{p}/bin/x-clang"), format!("{p}/bin/x-clang -m64")] {
            let env = vec![("CONDA_PREFIX".to_string(), p.clone()), ("CC".to_string(), cc.clone())];
            assert!(compilers_outside_prefix(&env).is_empty(), "{cc}");
        }
    }

    #[test]
    fn only_override_forms_are_scrubbed_at_run_time() {
        for k in [
            "TARGET_CC",
            "HOST_CXX",
            "CC_aarch64-apple-darwin",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER",
            "CC_FOR_BUILD",
        ] {
            assert!(is_tool_override_var(k), "{k}");
        }
        for k in ["CC", "SIZE", "STRINGS", "LD", "AS", "LIBTOOL"] {
            assert!(!is_tool_override_var(k), "{k}");
            assert!(!is_override_var(k), "{k}");
        }
        for k in [
            "TARGET_CFLAGS",
            "HOST_CXXFLAGS",
            "CFLAGS_aarch64_apple_darwin",
            "CXXFLAGS_x86_64-unknown-linux-gnu",
            "DEBUG_CFLAGS_aarch64-apple-darwin",
            "CC_wasm32-wasip1",
            "GCC_AR_x86_64-unknown-linux-gnu",
        ] {
            assert!(is_override_var(k), "{k}");
        }
        for k in ["CFLAGS", "LDFLAGS", "CFLAGS_EXTRA", "CC_wrapper", "AR_opts"] {
            assert!(!is_override_var(k), "{k}");
        }
    }

    #[test]
    fn cc_rs_target_forms_are_tool_vars() {
        for k in [
            "CC", "TARGET_CC", "HOST_CXX", "CC_aarch64-apple-darwin", "CC_aarch64_apple_darwin",
            "AR_x86_64_unknown_linux_gnu", "TARGET_AR", "CC_FOR_BUILD",
            "CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER",
        ] {
            assert!(is_tool_var(k), "{k}");
        }
        for k in [
            "CFLAGS", "LD_LIBRARY_PATH", "CC_ENABLE_DEBUG_OUTPUT", "CFLAGS_aarch64_apple_darwin",
            "CONDA_BACKUP_CC", "PIXI_PROJECT_NAME",
        ] {
            assert!(!is_tool_var(k), "{k}");
        }
    }

    /// The pixi mim provisions sources activate.d from its shell-hook, which the
    /// capture and the container activation rely on to activate only once.
    #[test]
    #[ignore = "requires pixi + network; run with `cargo test -- --ignored`"]
    fn live_shell_hook_sources_activate_d() {
        let pixi = find_pixi();
        let dir = tempfile::tempdir().unwrap();
        write_manifest(
            dir.path(),
            &format!(
                "[workspace]\nname = \"morloc-live-test\"\nchannels = [\"conda-forge\"]\n\
                 platforms = [\"{}\"]\n\n[dependencies]\n\"c-compiler\" = \"<2\"\n",
                crate::platform::conda_platform()
            ),
        )
        .unwrap();
        solve(dir.path(), &pixi, None, None).expect("pixi solve");
        let out = Command::new(&pixi)
            .args(["shell-hook", "--shell", "bash", "--manifest-path"])
            .arg(dir.path().join("pixi.toml"))
            .output()
            .unwrap();
        let hook = String::from_utf8_lossy(&out.stdout);
        assert!(hook.contains("/etc/conda/activate.d/"), "{hook}");
    }

    #[test]
    #[ignore = "requires pixi + network; run with `cargo test -- --ignored`"]
    fn live_solve_and_capture_activation() {
        let pixi = find_pixi();
        let dir = tempfile::tempdir().unwrap();
        // cxx-compiler (not c-compiler alone) pulls the binutils activation that
        // exports $AR, which the capture must preserve.
        write_manifest(
            dir.path(),
            &format!(
                "[workspace]\nname = \"morloc-live-test\"\nchannels = [\"conda-forge\"]\n\
                 platforms = [\"{}\"]\n\n[dependencies]\n\"cxx-compiler\" = \"<2\"\n",
                crate::platform::conda_platform()
            ),
        )
        .unwrap();
        solve(dir.path(), &pixi, None, None).expect("pixi solve");
        let act = capture_activation(dir.path(), &pixi, None, None).expect("capture activation");
        let get = |k: &str| act.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.clone());
        assert!(get("CONDA_PREFIX").is_some(), "no CONDA_PREFIX captured");
        let path = get("PATH").expect("PATH captured");
        assert!(path.contains(".pixi/envs"), "conda bin not first on PATH: {path}");
        // activate.d exports (not just shell-hook lines) must be captured;
        // without them cc-rs cannot find the archiver.
        assert!(get("AR").is_some(), "no $AR captured (activate.d not sourced)");
        assert!(get("CC").is_some(), "no $CC captured (activate.d not sourced)");
    }
}
