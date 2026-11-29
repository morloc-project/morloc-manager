//! Where an environment's runtime comes from: a release, a local runtime
//! directory a developer assembled, or a source tree built in a dev shell.

use crate::config as cfg;
use crate::error::{ManagerError, Result};
use crate::types::*;
use crate::paths::expand_tilde;
use crate::provision;
use crate::arch;
use crate::paths::DEV_BIN_SUBDIR;

/// Resolve a raw `--dev` path to a canonical morloc source tree: expand `~`,
/// canonicalize, and validate the layout. The single entry point for turning a
/// user-supplied path into a validated source, so the checks can't drift between
/// the interactive prompt and the CLI-flag paths.
pub(crate) fn resolve_dev_source(raw: &str) -> std::result::Result<std::path::PathBuf, String> {
    let abs = std::fs::canonicalize(expand_tilde(raw))
        .map_err(|e| format!("--dev path {raw} is not accessible: {e}"))?;
    // The path is persisted as a String and reused verbatim as a bind-mount host
    // path, so reject a non-UTF-8 path here rather than lossily mangling it later.
    if abs.to_str().is_none() {
        return Err(format!(
            "--dev path {} contains non-UTF-8 characters, which morloc cannot record",
            abs.display()
        ));
    }
    morloc_deps::layout::validate_source(&abs)?;
    Ok(abs)
}

/// Resolve, validate, and canonicalize a `--local-runtime` directory: a
/// developer-assembled runtime store of a `morloc` binary and a `runtime/`
/// workspace source (typically both symlinks into a working tree), adopted in
/// place of a downloaded release. Mirrors `resolve_dev_source`: the path is
/// persisted as a String and re-read live on later operations, so a non-UTF-8
/// path is rejected here.
pub(crate) fn resolve_local_runtime(raw: &str) -> std::result::Result<std::path::PathBuf, String> {
    let abs = std::fs::canonicalize(expand_tilde(raw))
        .map_err(|e| format!("--local-runtime path {raw} is not accessible: {e}"))?;
    if abs.to_str().is_none() {
        return Err(format!(
            "--local-runtime path {} contains non-UTF-8 characters, which morloc cannot record",
            abs.display()
        ));
    }
    let src_name = provision::runtime_src_dir(std::path::Path::new(""));
    let src_name = src_name.display();
    let morloc_bin = provision::runtime_morloc_bin(&abs);
    if !morloc_bin.is_file() {
        return Err(format!(
            "--local-runtime dir {} has no `morloc` binary (expected {}). Assemble the \
             dir with a `morloc` symlink to your built compiler and a `{src_name}` symlink to \
             the compiler's runtime/ directory.",
            abs.display(),
            morloc_bin.display()
        ));
    }
    let cargo = provision::runtime_src_dir(&abs).join("Cargo.toml");
    if !cargo.is_file() {
        return Err(format!(
            "--local-runtime dir {} has no runtime workspace (expected {}). Make a \
             `{src_name}` symlink to the compiler's runtime/ directory.",
            abs.display(),
            cargo.display()
        ));
    }
    Ok(abs)
}

/// Reduce a reported morloc version string to the local-runtime version tag: the
/// major.minor.patch with a `-local` prerelease suffix (any existing prerelease is
/// dropped, so the result is always `x.y.z-local`). The input is the version the
/// local binary reports -- taken from the lang-support table (which is emitted on
/// the host, or in a container when the host cannot exec the binary), never from a
/// separate host-only `--version` probe, so container envs work on NixOS/musl.
/// This records as a valid `Version` (`Some`, never `None`), is never mistaken for
/// a release, and is never used as a download target. `ctx` names the binary for
/// error messages.
pub(crate) fn local_version_tag(reported_version: &str, ctx: &std::path::Path) -> Result<String> {
    let v = Version::from_command_output(reported_version).ok_or_else(|| {
        ManagerError::EnvError(format!(
            "could not parse a morloc version reported by {}: {}",
            ctx.display(),
            reported_version.trim()
        ))
    })?;
    Ok(format!("{}.{}.{}-local", v.major, v.minor, v.patch))
}

/// Stage a dev env's dependency agent (a `mim` binary) into its runtime-bin mount
/// (`dev-bin` -> CONTAINER_RUNTIME_BIN), run in-container as `mim sync ...`. Stages
/// the mim matching the container's Linux platform -- the running mim on a Linux
/// host, or the release binary downloaded for a foreign host; set `MORLOC_MIM_ENV`
/// to a locally-built mim to test one. A dev env is a container, so the staged
/// binary must match the container platform, not necessarily the host.
pub(crate) fn stage_dev_agent(scope: Scope, name: &str, arch: arch::Arch) -> Result<()> {
    let src = provision::mim_for_triple(&provision::Trust::for_env(scope, name), scope, arch.release_triple())?;
    let dest_dir = cfg::env_data_dir(scope, name)?.join(DEV_BIN_SUBDIR);
    std::fs::create_dir_all(&dest_dir).map_err(|e| {
        ManagerError::EnvError(format!("cannot create {}: {e}", dest_dir.display()))
    })?;
    provision::stage_mim_agent(&src, &dest_dir)?;
    eprintln!("Staged the dependency agent (mim) from {}", src.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_version_tag_formats_with_local_suffix() {
        let ctx = std::path::Path::new("morloc");
        // Bare version, and a "morloc <version>" style line, both reduce to x.y.z-local.
        assert_eq!(local_version_tag("0.98.3", ctx).unwrap(), "0.98.3-local");
        assert_eq!(local_version_tag("morloc 0.98.3\n", ctx).unwrap(), "0.98.3-local");
        // Any prerelease on the binary is dropped -- the tag is always `-local`.
        assert_eq!(local_version_tag("0.98.3-rc.1", ctx).unwrap(), "0.98.3-local");
        // The tag parses back as a valid Version (records as Some, never None).
        let v: Version = local_version_tag("0.98.3", ctx).unwrap().parse().unwrap();
        assert_eq!(v.prerelease.as_deref(), Some("local"));
        // Unparseable output is a loud error, not a silent None.
        assert!(local_version_tag("not-a-version", ctx).is_err());
    }

    #[test]
    fn resolve_local_runtime_validates_dir_shape() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Missing morloc binary: rejected.
        assert!(resolve_local_runtime(root.to_str().unwrap()).is_err());
        // Add morloc but no runtime workspace: still rejected.
        std::fs::write(root.join("morloc"), b"#!/bin/true\n").unwrap();
        assert!(resolve_local_runtime(root.to_str().unwrap()).is_err());
        // Add the runtime workspace: accepted, and the path is canonicalized.
        std::fs::create_dir_all(root.join("runtime")).unwrap();
        std::fs::write(root.join("runtime").join("Cargo.toml"), b"[workspace]\n").unwrap();
        let resolved = resolve_local_runtime(root.to_str().unwrap()).unwrap();
        assert_eq!(resolved, std::fs::canonicalize(root).unwrap());
    }

    /// The repair each refusal suggests builds the layout the check accepts.
    #[test]
    fn resolve_local_runtime_advice_names_the_directory_it_checks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let src = provision::runtime_src_dir(std::path::Path::new(""));
        let want = format!("`{}` symlink", src.display());
        let no_bin = resolve_local_runtime(root.to_str().unwrap()).unwrap_err();
        assert!(no_bin.contains(&want), "{no_bin}");
        std::fs::write(root.join("morloc"), b"#!/bin/true\n").unwrap();
        let no_src = resolve_local_runtime(root.to_str().unwrap()).unwrap_err();
        assert!(no_src.contains(&want), "{no_src}");
    }
}
