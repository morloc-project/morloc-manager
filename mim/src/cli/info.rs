//! How `mim info` reads as text.

use crate::environment;
use crate::pixi;
use crate::envinfo;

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

/// `mim info`: the host's configuration and environments, or one
/// environment in detail.
pub(super) fn info(name: Option<String>, system: bool, packages: bool, json: bool) -> crate::error::Result<()> {
    let Some(env_name) = name else {
        let o = envinfo::overview();
        if json {
            println!("{}", serde_json::to_string_pretty(&o).unwrap());
        } else {
            print!("{}", overview_text(&o));
        }
        return Ok(());
    };
    let scope = envinfo::report_scope(&env_name, system)?;
    // ENV-6
    if let Some(command) = crate::changing::interrupted(scope, &env_name) {
        eprintln!("{}", crate::changing::interrupted_warning(&env_name, &command));
    }
    let report = envinfo::env_report(scope, &env_name)?;
    match (packages, json) {
        (true, true) => println!("{}", serde_json::to_string_pretty(&report.dependencies.packages).unwrap()),
        (true, false) => print!("{}", packages_text(&report.dependencies.packages)),
        (false, true) => println!("{}", serde_json::to_string_pretty(&report).unwrap()),
        (false, false) => print!("{}", env_text(&report)),
    }
    Ok(())
}

/// `info <env> --packages`: the full locked world, one per line.
fn packages_text(locked: &[pixi::LockedPackage]) -> String {
    if locked.is_empty() {
        return "No packages: environment not solved yet (run `update`).\n".to_string();
    }
    let mut out = format!("Packages (locked, {}):\n", locked.len());
    for p in locked {
        out.push_str(&format!("  {:<28} {:<14} [{}]\n", p.name, p.version, p.kind));
    }
    out
}

/// A file the env refers to, flagged `(MISSING)` when it is not on disk so a half-built
/// environment is obvious.
fn artifact(a: &envinfo::Artifact) -> String {
    if a.exists { a.path.clone() } else { format!("{} (MISSING)", a.path) }
}

fn artifact_or_none(a: &Option<envinfo::Artifact>) -> String {
    a.as_ref().map(artifact).unwrap_or_else(|| "none".to_string())
}

/// `info <env>`.
fn env_text(r: &envinfo::EnvReport) -> String {
    let mut out = String::new();
    let mut line = |l: String| {
        out.push_str(&l);
        out.push('\n');
    };
    let f = &r.facts;
    line(format!("Name:      {}", r.name));
    line(format!("Scope:     {}", r.scope));
    line(format!("Default:   {}", if r.is_default { "yes" } else { "no" }));
    line(format!("Backend:   {}", r.backend));
    if let Some(a) = r.arch {
        let how = if a.is_foreign_to_host() { "emulated on this host" } else { "native" };
        line(format!("Arch:      {a}  ({how})"));
    }
    if let Some(dev) = &r.dev {
        line("Mode:      dev (compiler built from source by developer)".to_string());
        line(format!("  Source:      {}", dev.source));
    }
    if let Some(lr) = &r.local_runtime {
        line("Mode:      local runtime (adopted from a local build)".to_string());
        line(format!("  Runtime:     {}", lr.source));
    }
    if let Some(ver) = &r.morloc_version {
        let what = if r.dev.is_some() { "Stdlib" } else { "Morloc" };
        line(format!("{what}:    {ver}"));
    }
    line(format!(
        "Status:    {}",
        if r.materialized { "materialized" } else { "not materialized (run `update`)" }
    ));
    if let Some(c) = &r.cert_bundle {
        line(format!(
            "CA bundle: {}  ({} certificate(s), source not owned by mim)",
            c.source,
            c.fingerprints.len()
        ));
    }
    if let Some(d) = &r.dotfiles {
        line(format!("Dotfiles:  {}  ({} file(s); `modify --no-dotfiles` takes them back)", d.source, d.files));
    }

    let dirs = &r.folders;
    line(String::new());
    line("Folders (host):".to_string());
    line(format!("  Data dir:     {}", dirs.data_dir));
    match f.engine {
        None => line(format!("  Runtime:      {}  (shared with state)", dirs.runtime)),
        Some(_) => line(format!("  Runtime:      {}", dirs.runtime)),
    }
    line(format!("  Pixi:         {}", dirs.pixi));
    line(format!("  Requirements: {}", dirs.requirements));
    line(format!("  Cache:        {}", dirs.cache));
    if let Some(h) = &dirs.home {
        match dirs.mount_home {
            Some(_) => line(format!("  Home:         {h}  (host-mounted $HOME; kept by `mim rm`)")),
            None => line(format!("  Home:         {h}  (shell $HOME; drop dotfiles here)")),
        }
    }
    line(format!("  Config:       {}", dirs.config));

    line(String::new());
    line("Environment (exported into run/serve):".to_string());
    for (k, v) in &r.environment {
        line(format!("  {k}={v}"));
    }

    let deps = &r.dependencies;
    line(String::new());
    line("Dependencies (locked):".to_string());
    if deps.packages.is_empty() {
        line("  not solved yet (run `update`)".to_string());
    } else {
        let runtimes = envinfo::info_runtimes(&deps.packages, &deps.pinned);
        if !runtimes.is_empty() {
            line(format!("  Languages:  {}", runtimes.join(", ")));
        }
        line(format!(
            "  {} packages in the solved world (`info {} --packages` for the full list)",
            deps.packages.len(),
            f.env_name
        ));
    }
    for (label, items, sep) in [
        ("Programs:  ", &deps.installed, ", "),
        ("Pinned:    ", &deps.pinned, ", "),
        ("System:    ", &deps.system_packages, " "),
        ("Conda:     ", &deps.conda_packages, " "),
        ("Pin files: ", &deps.module_pins, ", "),
    ] {
        if !items.is_empty() {
            line(format!("  {label} {}", items.join(sep)));
        }
    }

    if let (Some(engine), Some(c)) = (f.engine, &r.container) {
        line(String::new());
        line("Container:".to_string());
        if engine.is_oci() {
            if let Some(img) = &c.image {
                line(format!("  Image:        {img}"));
            }
            line(format!("  Base image:   {}", c.base_image.as_deref().unwrap_or_default()));
            line(format!("  SHM size:     {}", c.shm_size.as_deref().unwrap_or_default()));
            line(format!("  Dockerfile:   {}", artifact_or_none(&f.dockerfile)));
        } else {
            if let Some(img) = &c.image {
                line(format!("  Image:        {img}  (OCI fallback)"));
            }
            line(format!("  Base SIF:     {}", artifact_or_none(&f.base_sif)));
            if let Some(a) = &f.layered_sif {
                line(format!("  Layered SIF:  {}", artifact(a)));
            }
            line(format!("  Def file:     {}", artifact_or_none(&f.deffile)));
            if let Some(a) = &f.fallback_dockerfile {
                line(format!("  Dockerfile:   {} (OCI fallback)", artifact(a)));
            }
        }
        match &f.flag_file {
            Some(path) => {
                line(format!("  Flags:        {path}"));
                for (label, flags) in &f.phase_flags {
                    line(format!("    {label:<6}      {}", flags.join(" ")));
                }
            }
            None => line("  Flags:        none (`mim modify --flagfile <file>` to add)".to_string()),
        }
    }
    out
}

/// `info` with no environment.
fn overview_text(o: &envinfo::Overview) -> String {
    let mut out = String::new();
    let mut line = |l: String| {
        out.push_str(&l);
        out.push('\n');
    };
    line(format!("Default:        {}", o.default));
    line(format!("Local engine:   {}", o.local_engine));
    line(format!("System engine:  {}", o.system_engine));
    line(format!("SELinux:        {}", o.selinux));
    line("\nDirectories:".to_string());
    for (key, label) in envinfo::OVERVIEW_DIRS {
        let d = &o.directories[key];
        let status = if d.exists { "exists" } else { "not found" };
        line(format!("  {:<20} {} ({})", label, d.path, status));
    }
    let listing = |e: &environment::EnvInfo| {
        let default_mark = if e.is_default { " (default)" } else { "" };
        format!("  {}{}{}", e.name, env_version_marker(e), default_mark)
    };
    line("\nLocal environments:".to_string());
    if o.local.is_empty() {
        line("  (none)".to_string());
    }
    for e in &o.local {
        line(listing(e));
    }
    if !o.system.is_empty() {
        line("\nSystem environments:".to_string());
        for e in &o.system {
            line(listing(e));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Version;
    use crate::arch;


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


    /// `info` with no environment, as text.
    #[test]
    fn the_overview_reads_as_text() {
        let env = |name: &str, is_default| environment::EnvInfo {
            name: name.to_string(),
            morloc_version: Some(Version::new(0, 98, 1)),
            is_default,
            is_dev: false,
            arch: None,
        };
        let directories = envinfo::OVERVIEW_DIRS
            .iter()
            .enumerate()
            .map(|(i, (key, _))| {
                (key.to_string(), envinfo::DirInfo { path: format!("/d{i}"), exists: i % 2 == 0 })
            })
            .collect();
        let mut o = envinfo::Overview {
            default: "a".to_string(),
            local_engine: "podman".to_string(),
            system_engine: "unset".to_string(),
            selinux: "not detected".to_string(),
            directories,
            local: vec![env("a", true), env("b", false)],
            system: vec![env("s", false)],
        };
        assert_eq!(
            overview_text(&o),
            "Default:        a\nLocal engine:   podman\nSystem engine:  unset\nSELinux:        not detected\n\n\
             Directories:\n  Config (local)       /d0 (exists)\n  Data (local)         /d1 (not found)\n  \
             Config (system)      /d2 (exists)\n  Data (system)        /d3 (not found)\n\nLocal environments:\n  \
             a [0.98.1] (default)\n  b [0.98.1]\n\nSystem environments:\n  s [0.98.1]\n"
        );
        o.local.clear();
        o.system.clear();
        assert!(overview_text(&o).ends_with("\nLocal environments:\n  (none)\n"));
    }
}
