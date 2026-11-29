//! What a user hands mim as inputs: package lists, the module-pin snapshots
//! deposited into an environment, and `--env-var`/`--env-file` variables.

use crate::error::{ManagerError, Result};
use crate::paths::expand_tilde;
use crate::provision;

/// Strip a `#` comment from a package-file line. The `#` counts as a comment only
/// at line start or after whitespace, so a spec that itself contains `#` (rare in
/// conda/apt names) is not silently truncated mid-token: `a # b` -> `a`, `a#b`
/// stays whole.
fn strip_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'#' && (i == 0 || bytes[i - 1].is_ascii_whitespace()) {
            return &line[..i];
        }
    }
    line
}

/// Parse a package-list file: one spec per line, blank lines ignored, `#`
/// comments stripped (see `strip_line_comment`), duplicates dropped preserving
/// first-seen order. Serves both `--system-packages-file` (apt names) and
/// `--conda-packages-file` (conda match-specs).
fn parse_package_lines(text: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    text.lines()
        .map(strip_line_comment)
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .filter(|l| seen.insert(*l))
        .map(str::to_string)
        .collect()
}

/// Read a package-list file into its deduped package list. A named file that
/// cannot be read is a hard error, not a silent empty list.
pub(crate) fn read_package_file(path: &str) -> Result<Vec<String>> {
    let text = read_list_file(std::path::Path::new(path), path, "package file", "one package per line")?;
    Ok(parse_package_lines(&text))
}

/// Read a user-named list file. A directory is rejected by name: the read
/// syscall's own "Is a directory (os error 21)" says nothing about what the
/// field wanted, and reads like a permissions fault rather than a mis-typed
/// path. `shown` is the path as the user wrote it (before `~` expansion), so
/// the message quotes what they typed.
fn read_list_file(
    path: &std::path::Path,
    shown: &str,
    what: &str,
    expected: &str,
) -> Result<String> {
    if path.is_dir() {
        return Err(ManagerError::EnvError(format!(
            "{what} '{shown}' is a directory, not a file (expected {expected})"
        )));
    }
    std::fs::read_to_string(path)
        .map_err(|e| ManagerError::EnvError(format!("cannot read {what} '{shown}': {e}")))
}

/// Read `--modules-file` sources into (basename, verbatim content) pairs, up
/// front, so a bad path aborts before any provisioning. The content is passed
/// through unparsed -- the compiler validates snapshot lines when it loads them.
pub(crate) fn read_snapshot_files(paths: &[String]) -> Result<Vec<(String, String)>> {
    paths
        .iter()
        .map(|p| {
            let content = read_list_file(
                &expand_tilde(p),
                p,
                "modules file",
                "one `name hash` pin per line",
            )?;
            let basename = std::path::Path::new(p)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "snapshot.txt".to_string());
            Ok((basename, content))
        })
        .collect()
}

/// Deposit module-pin snapshot files into the env's `snapshots/` directory (the
/// path the compiler reads on demand: `$MORLOC_STATE/snapshots/`). Each write is
/// atomic (temp + rename) so a reader never sees a partial file. mim NEVER
/// installs the modules; the compiler pulls them lazily at build time.
/// Parse `name hash` lines from a snapshot file (ignoring `#` comments and
/// blanks), mirroring the compiler's parseSnapshotLine, for deposit-time
/// validation only.
fn parse_snapshot_pins(content: &str) -> Vec<(String, String)> {
    content
        .lines()
        .filter_map(|line| {
            let body = line.split('#').next().unwrap_or("");
            let mut it = body.split_whitespace();
            match (it.next(), it.next()) {
                (Some(name), Some(hash)) => Some((name.to_string(), hash.to_string())),
                _ => None,
            }
        })
        .collect()
}

/// Reject a snapshot deposit that would silently lose pins or poison the env:
/// (1) two files in this deposit sharing a basename (the second clobbers the
/// first on disk), and (2) a module pinned to two different hashes across the
/// deposit and the env's existing snapshot files -- which the compiler's
/// loadSnapshot would otherwise turn into a hard error on every later build.
fn validate_snapshot_set(env_dir: &std::path::Path, files: &[(String, String)]) -> Result<()> {
    use std::collections::{BTreeMap, BTreeSet};
    let mut basenames = BTreeSet::new();
    for (basename, _) in files {
        if !basenames.insert(basename.as_str()) {
            return Err(ManagerError::EnvError(format!(
                "two --modules-file arguments share the basename '{basename}'; the second \
                 would silently overwrite the first in the environment -- rename one."
            )));
        }
    }
    // Effective set = this deposit + existing snapshot files it does not replace.
    let mut effective: Vec<(String, String)> = files.to_vec();
    let dir = env_dir.join("snapshots");
    let removing = removal_pending(env_dir).unwrap_or_default();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            // Dotfiles, files this deposit overwrites, and files being removed.
            if name.starts_with('.') || basenames.contains(name.as_str()) || removing.contains(&name) {
                continue;
            }
            if let Ok(content) = std::fs::read_to_string(e.path()) {
                effective.push((name, content));
            }
        }
    }
    let mut pins: BTreeMap<String, (String, String)> = BTreeMap::new();
    for (file, content) in &effective {
        for (module, hash) in parse_snapshot_pins(content) {
            match pins.get(&module) {
                Some((prev_hash, prev_file)) if prev_hash != &hash => {
                    return Err(ManagerError::EnvError(format!(
                        "conflicting pins for module '{module}': {prev_hash} (in {prev_file}) vs \
                         {hash} (in {file}); one environment holds one hash per module."
                    )));
                }
                Some(_) => {}
                None => {
                    pins.insert(module, (hash, file.clone()));
                }
            }
        }
    }
    Ok(())
}

/// The module-pin files deposited in an environment, by name, sorted. These are
/// the names `--no-modules-file` accepts; `mim info` lists them so removal is not
/// a guess.
pub(crate) fn deposited_snapshot_names(env_dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = match std::fs::read_dir(env_dir.join("snapshots")) {
        Ok(entries) => entries
            .flatten()
            .filter(|e| e.path().is_file())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with('.'))
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

/// Fail unless each of `names` is a pin file deposited in `env_dir`, or one a
/// removal left part-way is removing.
pub(crate) fn require_deposited(env_dir: &std::path::Path, names: &[String]) -> Result<()> {
    let removing = removal_pending(env_dir).unwrap_or_default();
    match names.iter().find(|n| !removing.contains(n) && !env_dir.join("snapshots").join(n).is_file()) {
        Some(name) => Err(ManagerError::EnvError(format!(
            "environment has no deposited pin file named '{name}'. Run \
             `mim info <env>` to see the deposited names."
        ))),
        None => Ok(()),
    }
}

/// Reject a `--no-modules-file` argument that is not a plain deposited filename.
/// The value names a file mim itself wrote into `snapshots/`, so anything with a
/// path separator or a `..` component is a mistake (most likely the host path the
/// file was deposited FROM) and must never be joined onto the snapshots dir.
pub(crate) fn validate_snapshot_removals(names: &[String]) -> Result<()> {
    for name in names {
        let bad = name.is_empty()
            || name.contains('/')
            || name.contains('\\')
            || std::path::Path::new(name).components().count() != 1
            || name == "."
            || name == "..";
        if bad {
            return Err(ManagerError::EnvError(format!(
                "--no-modules-file takes the NAME of a deposited pin file, not a path: \
                 '{name}'. Run `mim info <env>` to see the deposited names."
            )));
        }
    }
    Ok(())
}

/// Remove deposited module-pin files by name and report the modules that lose
/// their last pin as a result. A name that is not deposited is an error.
///
/// Removal can only ever shrink the pin set, so it cannot create the cross-file
/// hash conflict `validate_snapshot_set` guards against -- but it can leave a
/// module unpinned (resolving at latest), which the returned names let the caller
/// warn about.
pub(crate) fn remove_snapshot_files(env_dir: &std::path::Path, names: &[String]) -> Result<Vec<String>> {
    use std::collections::BTreeSet;
    require_deposited(env_dir, names)?;
    let dir = env_dir.join("snapshots");
    // ENV-6: the removal is recorded whole before any file goes, so running it
    // again finishes one left part-way.
    let mut all = removal_pending(env_dir).unwrap_or_default();
    all.extend(names.iter().filter(|n| !all.contains(n)).cloned().collect::<Vec<_>>());
    let mut removed_pins: BTreeSet<String> = BTreeSet::new();
    for name in &all {
        if let Ok(content) = std::fs::read_to_string(dir.join(name)) {
            removed_pins.extend(parse_snapshot_pins(&content).into_iter().map(|(m, _)| m));
        }
    }
    crate::config::write_config(&removal_path(env_dir), &all)?;
    finish_snapshot_removal(env_dir)?;
    // A module still named by a surviving file keeps its pin, so subtract what
    // remains rather than reporting everything the removed files mentioned.
    let mut surviving: BTreeSet<String> = BTreeSet::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            if let Ok(content) = std::fs::read_to_string(e.path()) {
                surviving.extend(parse_snapshot_pins(&content).into_iter().map(|(m, _)| m));
            }
        }
    }
    Ok(removed_pins.difference(&surviving).cloned().collect())
}

fn removal_path(env_dir: &std::path::Path) -> std::path::PathBuf {
    env_dir.join("snapshots").join(".removing.json")
}

/// The pin files a removal left part-way was removing.
pub(crate) fn removal_pending(env_dir: &std::path::Path) -> Option<Vec<String>> {
    let names: Vec<String> = crate::config::read_config(&removal_path(env_dir)).ok()?;
    validate_snapshot_removals(&names).ok()?;
    Some(names)
}

fn finish_snapshot_removal(env_dir: &std::path::Path) -> Result<()> {
    let path = removal_path(env_dir);
    let names: Vec<String> = crate::config::read_config(&path)?;
    validate_snapshot_removals(&names)?;
    for name in &names {
        let file = env_dir.join("snapshots").join(name);
        match std::fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(ManagerError::EnvError(format!("cannot remove {}: {e}", file.display())));
            }
            _ => {}
        }
    }
    std::fs::remove_file(&path)
        .map_err(|e| ManagerError::EnvError(format!("cannot remove {}: {e}", path.display())))
}

pub(crate) fn deposit_snapshot_files(env_dir: &std::path::Path, files: &[(String, String)]) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    validate_snapshot_set(env_dir, files)?;
    // A file deposited again is no longer one a stopped removal removes.
    if let Some(pending) = removal_pending(env_dir) {
        let rest: Vec<String> = pending.into_iter().filter(|n| !files.iter().any(|(b, _)| b == n)).collect();
        let path = removal_path(env_dir);
        if rest.is_empty() {
            std::fs::remove_file(&path)
                .map_err(|e| ManagerError::EnvError(format!("cannot remove {}: {e}", path.display())))?;
        } else {
            crate::config::write_config(&path, &rest)?;
        }
    }
    let dir = env_dir.join("snapshots");
    std::fs::create_dir_all(&dir).map_err(|e| {
        ManagerError::EnvError(format!("cannot create {}: {e}", dir.display()))
    })?;
    for (basename, content) in files {
        let dest = dir.join(basename);
        let tmp = dir.join(format!(".{basename}.tmp"));
        std::fs::write(&tmp, content)
            .and_then(|_| std::fs::rename(&tmp, &dest))
            .map_err(|e| {
                ManagerError::EnvError(format!(
                    "cannot deposit snapshot '{}': {e}",
                    dest.display()
                ))
            })?;
    }
    Ok(())
}

/// A new environment's module-pin snapshots: the default stdlib snapshot (fetched
/// per morloc version) plus any user `--modules-file` files.
pub(crate) struct SnapshotPlan {
    /// `--no-default-modules`: skip fetching/depositing the default stdlib snapshot.
    pub(crate) no_default: bool,
    /// `--modules-file` sources, read to (basename, verbatim content).
    pub(crate) user_files: Vec<(String, String)>,
}

/// Deposit an environment's module-pin snapshots. The default stdlib snapshot for
/// `morloc_version` is deposited FIRST (as `stdlib.txt`), then the user's
/// `--modules-file` files -- so a same-named user file deterministically wins
/// (an intentional in-place override) rather than depending on directory order.
/// Fetching the default is best-effort: a missing release asset degrades to "no
/// default", never a provisioning failure. The compiler treats every file the
/// same and errors only on a genuine cross-file hash conflict.
pub(crate) fn deposit_env_snapshots(
    trust: &provision::Trust,
    env_dir: &std::path::Path,
    morloc_version: Option<&str>,
    plan: &SnapshotPlan,
) -> Result<()> {
    let mut files: Vec<(String, String)> = Vec::new();
    // A user-supplied `stdlib.txt` replaces the default outright (rather than
    // colliding by filename); otherwise fetch the release default and warn -- not
    // silently skip -- if it is unavailable, since the env then loses its pins.
    let user_overrides_default = plan.user_files.iter().any(|(b, _)| b == "stdlib.txt");
    if !plan.no_default && !user_overrides_default {
        if let Some(version) = morloc_version {
            match provision::fetch_stdlib_snapshot(trust, version) {
                Some(content) => files.push(("stdlib.txt".to_string(), content)),
                None => eprintln!(
                    "warning: could not fetch the default stdlib snapshot for morloc {version} \
                     (offline, or this release has no stdlib-snapshot.txt asset); stdlib modules \
                     in this environment will resolve to latest rather than a pinned set. \
                     Deposit one explicitly with --modules-file, or use --no-default-modules to \
                     silence this."
                ),
            }
        }
    }
    files.extend_from_slice(&plan.user_files);
    deposit_snapshot_files(env_dir, &files)
}

/// Parse env vars from --env flags and --env-file, returning (key, value) pairs.
pub(crate) fn collect_env_vars(
    env_flags: &[String],
    env_file: Option<&str>,
) -> Result<Vec<(String, String)>> {
    let mut result = Vec::new();

    if let Some(path) = env_file {
        let contents = std::fs::read_to_string(path).map_err(|e| {
            ManagerError::EnvError(format!("Cannot read env file {path}: {e}"))
        })?;
        for line in contents.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                result.push((k.to_string(), v.to_string()));
            }
        }
    }

    for entry in env_flags {
        if let Some((k, v)) = entry.split_once('=') {
            result.push((k.to_string(), v.to_string()));
        } else {
            // Bare key — pass through from host environment
            if let Ok(v) = std::env::var(entry) {
                result.push((entry.clone(), v));
            } else {
                eprintln!("Warning: env var '{entry}' not set in host environment, skipping");
            }
        }
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_snapshot_files_uses_basename_and_verbatim_content() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("my-snap.txt");
        std::fs::write(&p, "root-py abc\n# comment\nmath-py def\n").unwrap();
        let got = read_snapshot_files(&[p.to_string_lossy().into_owned()]).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, "my-snap.txt");
        // content is passed through unparsed; the compiler validates it
        assert_eq!(got[0].1, "root-py abc\n# comment\nmath-py def\n");
    }

    #[test]
    fn read_snapshot_files_missing_path_errors() {
        let err = read_snapshot_files(&["/no/such/snapshot/file.txt".to_string()]).unwrap_err();
        assert!(err.to_string().contains("cannot read modules file"), "got: {err}");
    }

    #[test]
    fn deposit_snapshot_writes_named_files_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let files = vec![
            ("stdlib.txt".to_string(), "root-py abc123\n".to_string()),
            ("extra.txt".to_string(), "weena/foo def456\n".to_string()),
        ];
        deposit_snapshot_files(dir.path(), &files).unwrap();
        let snap = dir.path().join("snapshots");
        assert_eq!(std::fs::read_to_string(snap.join("stdlib.txt")).unwrap(), "root-py abc123\n");
        assert_eq!(std::fs::read_to_string(snap.join("extra.txt")).unwrap(), "weena/foo def456\n");
        // atomic writes leave no `.tmp` files behind
        let leftover_tmp = std::fs::read_dir(&snap)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"));
        assert!(!leftover_tmp, "temporary files should be renamed away");
    }

    #[test]
    fn remove_snapshot_files_deletes_named_files_and_reports_unpinned() {
        let dir = tempfile::tempdir().unwrap();
        deposit_snapshot_files(
            dir.path(),
            &[
                ("stdlib.txt".to_string(), "root-py abc123\nmath-py def456\n".to_string()),
                ("extra.txt".to_string(), "math-py def456\nweena/foo 999aaa\n".to_string()),
            ],
        )
        .unwrap();

        let unpinned =
            remove_snapshot_files(dir.path(), &["extra.txt".to_string()]).unwrap();
        let snap = dir.path().join("snapshots");
        assert!(!snap.join("extra.txt").exists(), "named file removed");
        assert!(snap.join("stdlib.txt").is_file(), "unnamed file untouched");
        // math-py is still pinned by stdlib.txt, so only weena/foo comes loose.
        assert_eq!(unpinned, vec!["weena/foo".to_string()]);
    }

    /// ENV-6: a removal of pin files that was interrupted is reported and
    /// finished by running it again.
    #[test]
    fn an_interrupted_pin_removal_is_finished_by_running_it_again() {
        let dir = tempfile::tempdir().unwrap();
        let pins = |n: &str| (n.to_string(), format!("{n} abc\n"));
        deposit_snapshot_files(dir.path(), &[pins("a.txt"), pins("b.txt"), pins("c.txt")]).unwrap();
        let names = vec!["a.txt".to_string(), "b.txt".to_string()];
        crate::config::write_config(&removal_path(dir.path()), &names).unwrap();
        std::fs::remove_file(dir.path().join("snapshots/a.txt")).unwrap();
        assert_eq!(removal_pending(dir.path()), Some(names.clone()));
        require_deposited(dir.path(), &names).unwrap();
        remove_snapshot_files(dir.path(), &names).unwrap();
        assert_eq!(deposited_snapshot_names(dir.path()), vec!["c.txt".to_string()]);
        assert_eq!(removal_pending(dir.path()), None);
        assert!(require_deposited(dir.path(), &names).is_err());

        // A file deposited again leaves the removal that was stopped.
        crate::config::write_config(&removal_path(dir.path()), &names).unwrap();
        deposit_snapshot_files(dir.path(), &[pins("a.txt")]).unwrap();
        assert_eq!(removal_pending(dir.path()), Some(vec!["b.txt".to_string()]));
        remove_snapshot_files(dir.path(), &["c.txt".to_string()]).unwrap();
        assert_eq!(deposited_snapshot_names(dir.path()), vec!["a.txt".to_string()]);
    }

    #[test]
    fn remove_snapshot_files_rejects_paths_not_names() {
        // The argument names a deposited file, so anything that could escape the
        // snapshots directory is refused before it is ever joined onto a path.
        for bad in ["../env.yaml", "a/b.txt", "/etc/passwd", "..", ".", ""] {
            let err = validate_snapshot_removals(&[bad.to_string()]).unwrap_err();
            assert!(
                err.to_string().contains("takes the NAME of a deposited pin file"),
                "should reject {bad:?}; got: {err}"
            );
        }
        assert!(validate_snapshot_removals(&["stdlib.txt".to_string()]).is_ok());
    }

    #[test]
    fn deposited_snapshot_names_lists_sorted_and_skips_dotfiles() {
        let dir = tempfile::tempdir().unwrap();
        assert!(deposited_snapshot_names(dir.path()).is_empty(), "no snapshots dir");
        deposit_snapshot_files(
            dir.path(),
            &[
                ("zeta.txt".to_string(), "a b\n".to_string()),
                ("alpha.txt".to_string(), "c d\n".to_string()),
            ],
        )
        .unwrap();
        std::fs::write(dir.path().join("snapshots/.hidden.tmp"), "x").unwrap();
        assert_eq!(
            deposited_snapshot_names(dir.path()),
            vec!["alpha.txt".to_string(), "zeta.txt".to_string()]
        );
    }

    #[test]
    fn deposit_snapshot_empty_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        deposit_snapshot_files(dir.path(), &[]).unwrap();
        assert!(!dir.path().join("snapshots").exists());
    }

    #[test]
    fn deposit_env_snapshots_no_default_deposits_only_user_files() {
        let dir = tempfile::tempdir().unwrap();
        let plan = SnapshotPlan {
            no_default: true,
            user_files: vec![("biocore.txt".to_string(), "x 111\n".to_string())],
        };
        // no_default: the default is never fetched, so this needs no network.
        deposit_env_snapshots(&provision::Trust::System, dir.path(), Some("0.0.0"), &plan).unwrap();
        let snap = dir.path().join("snapshots");
        assert_eq!(std::fs::read_to_string(snap.join("biocore.txt")).unwrap(), "x 111\n");
        assert!(!snap.join("stdlib.txt").exists());
    }

    #[test]
    fn parse_snapshot_pins_strips_comments_and_blanks() {
        let pins = parse_snapshot_pins("# header\nroot-py abc  # trailing\n\nmath def\nlonely\n");
        assert_eq!(
            pins,
            vec![
                ("root-py".to_string(), "abc".to_string()),
                ("math".to_string(), "def".to_string()),
            ]
        );
    }

    #[test]
    fn validate_snapshot_set_rejects_duplicate_basename() {
        let dir = tempfile::tempdir().unwrap();
        let files = vec![
            ("snapshot.txt".to_string(), "root a\n".to_string()),
            ("snapshot.txt".to_string(), "root a\n".to_string()),
        ];
        let err = validate_snapshot_set(dir.path(), &files).unwrap_err();
        assert!(err.to_string().contains("share the basename"), "got: {err}");
    }

    #[test]
    fn validate_snapshot_set_rejects_conflicting_pins() {
        let dir = tempfile::tempdir().unwrap();
        let files = vec![
            ("a.txt".to_string(), "root H1\n".to_string()),
            ("b.txt".to_string(), "root H2\n".to_string()),
        ];
        let err = validate_snapshot_set(dir.path(), &files).unwrap_err();
        assert!(err.to_string().contains("conflicting pins for module 'root'"), "got: {err}");
    }

    #[test]
    fn validate_snapshot_set_allows_same_hash_across_files() {
        let dir = tempfile::tempdir().unwrap();
        let files = vec![
            ("a.txt".to_string(), "root H1\nmath M1\n".to_string()),
            ("b.txt".to_string(), "root H1\ntensor T1\n".to_string()),
        ];
        assert!(validate_snapshot_set(dir.path(), &files).is_ok());
    }

    #[test]
    fn deposit_env_snapshots_none_version_skips_default() {
        let dir = tempfile::tempdir().unwrap();
        // No version => the default fetch is skipped (no network), no user files.
        let plan = SnapshotPlan { no_default: false, user_files: vec![] };
        deposit_env_snapshots(&provision::Trust::System, dir.path(), None, &plan).unwrap();
        assert!(!dir.path().join("snapshots").exists());
    }

    #[test]
    fn parse_package_lines_strips_comments_dedups_keeps_inner_hash() {
        // Whole-line and whitespace-preceded `#` are comments; an inner `#` with
        // no leading whitespace stays in the token; duplicates drop (first wins).
        let text = "# header\njq\n\nhyperfine>=1.18   # trailing\n  ripgrep  \njq\na#b\n#only\n";
        assert_eq!(
            parse_package_lines(text),
            vec![
                "jq".to_string(),
                "hyperfine>=1.18".to_string(),
                "ripgrep".to_string(),
                "a#b".to_string(),
            ],
        );
    }

    #[test]
    fn read_package_file_rejects_a_directory_by_name() {
        // A folder typed into a file field must fail with what went wrong, not
        // the bare "Is a directory (os error 21)" the read syscall gives, and
        // never with an empty package list.
        let dir = tempfile::tempdir().unwrap();
        let err = read_package_file(&dir.path().to_string_lossy()).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("is a directory, not a file"), "got: {msg}");
        assert!(msg.contains("one package per line"), "got: {msg}");
    }

    #[test]
    fn read_snapshot_files_rejects_a_directory_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let err = read_snapshot_files(&[dir.path().to_string_lossy().into_owned()]).unwrap_err();
        assert!(err.to_string().contains("is a directory, not a file"), "got: {err}");
    }

    #[test]
    fn read_package_file_errors_on_missing() {
        // A named-but-unreadable file is a hard error, not a silent empty list.
        let err = read_package_file("/no/such/pkgs.txt").unwrap_err();
        assert!(err.to_string().contains("cannot read package file"), "got: {err}");
    }

    #[test]
    fn collect_env_vars_parses_key_value() {
        let vars = collect_env_vars(&["FOO=bar".to_string(), "BAZ=qux=1".to_string()], None).unwrap();
        assert_eq!(vars, vec![
            ("FOO".to_string(), "bar".to_string()),
            ("BAZ".to_string(), "qux=1".to_string()),
        ]);
    }
}
