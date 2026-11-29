//! Files that make an interactive environment shell usable: the default bash
//! startup file, the per-launch bash rcfile and zsh ZDOTDIR that tag the prompt
//! and warn when startup files move the environment's prefix, and the editor
//! syntax files baked into container images.

use std::fs;
use std::path::{Path, PathBuf};
use crate::config as cfg;
use crate::types::Scope;

/// The built-in default bash startup file.
pub const DEFAULT_BASHRC: &str = include_str!("../assets/bashrc");

/// Name of the user's editable copy of the default, in mim's config dir.
pub const BASHRC_FILE: &str = "bashrc";

/// The user's editable copy of the default bash startup file.
pub fn bashrc_path(config_dir: &Path) -> PathBuf {
    config_dir.join(BASHRC_FILE)
}

/// The default bash startup file: the user's copy in `config_dir` when it is
/// readable, else the built-in, which is first written there (best-effort) so
/// the user has a file to edit.
pub fn default_bashrc(config_dir: &Path) -> String {
    let path = bashrc_path(config_dir);
    if let Ok(text) = fs::read_to_string(&path) {
        return text;
    }
    if !path.exists() && fs::create_dir_all(config_dir).is_ok() {
        let _ = fs::write(&path, DEFAULT_BASHRC);
    }
    DEFAULT_BASHRC.to_string()
}

/// Build-context directory holding the editor files, mirrored at `/` in the
/// image.
pub const EDITOR_CONTEXT_DIR: &str = "editor";

/// Editor files baked into an environment image: (path in the image, contents).
/// Ubuntu and Debian nano include `/usr/share/nano/*.nanorc`; vim's default
/// runtimepath includes `/usr/share/vim/vimfiles`.
pub const EDITOR_FILES: &[(&str, &str)] = &[
    ("usr/share/nano/morloc.nanorc", include_str!("../assets/editor/morloc.nanorc")),
    ("usr/share/vim/vimfiles/syntax/loc.vim", include_str!("../assets/editor/loc.vim")),
    (
        "usr/share/vim/vimfiles/ftdetect/loc.vim",
        "au BufRead,BufNewFile *.loc set filetype=loc\n",
    ),
];

/// System packages an environment image adds so its shell can edit files.
/// `vim` and not `vim-tiny`, which has no syntax highlighting.
pub const EDITOR_PACKAGES: &[&str] = &["vim", "nano"];

/// Write the editor files into `context/editor/`, mirroring their image paths.
pub fn stage_editor_files(context: &Path) -> std::io::Result<()> {
    for (rel, text) in EDITOR_FILES {
        let path = context.join(EDITOR_CONTEXT_DIR).join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, text)?;
    }
    Ok(())
}

/// Image cache-key fragment for the editor files. The Dockerfile names only
/// their directory, so their contents must ride the key for an edit to
/// rebuild the image.
pub fn editor_key_fragment() -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for (rel, text) in EDITOR_FILES {
        h.update(rel.as_bytes());
        h.update([0]);
        h.update(text.as_bytes());
        h.update([0]);
    }
    let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    format!("# editor-files: {hex}\n")
}

/// Filename, next to the rcfile, of the default bash startup file that runs when
/// the shell's home has no `~/.bashrc`. Written fresh each launch from
/// [`shellinit::default_bashrc`].
const DEFAULT_BASHRC_NAME: &str = ".morloc-bashrc";

/// Filename of the morloc-owned rcfile that tags an interactive `shell`
/// prompt with the environment name. It lives in the env data dir (native) or
/// the mounted state root (container), never in the user's home, so it is not
/// the user's `~/.bashrc` and never collides with it.
pub(crate) const SHELLRC_NAME: &str = ".morloc-shellrc";

/// Directory name of the morloc-owned `ZDOTDIR` used to tag a zsh prompt. zsh has
/// no `--rcfile`; it reads its startup files from `$ZDOTDIR`, so we point it at a
/// wrapper dir whose `.zshrc` sources the user's real init and then prepends the
/// tag, restoring `ZDOTDIR` afterwards. As with bash, no user file is written.
const ZDOTDIR_NAME: &str = ".morloc-zdotdir";

/// Startup-file lines that record the environment's conda prefix before the
/// user's own init runs. Paired with `SHELL_PREFIX_CHECK`.
const SHELL_PREFIX_CAPTURE: &str = "_morloc_prefix=\"${CONDA_PREFIX-}\"";

/// RUN-6: after the user's init has run, warn (never repair) when it moved
/// `CONDA_PREFIX` or dropped the prefix's `bin` from `PATH`; either leaves the
/// shell running another environment's tools. Valid in bash and zsh; `__ENV__`
/// is the environment's name.
const SHELL_PREFIX_CHECK: &str = r#"if [ -n "$_morloc_prefix" ]; then
  if [ "${CONDA_PREFIX-}" != "$_morloc_prefix" ]; then
    printf '%s\n' "mim: warning: your shell startup files changed CONDA_PREFIX to '${CONDA_PREFIX-}'." \
      "mim: environment '__ENV__' expects '$_morloc_prefix'; commands may use another environment's tools." >&2
  fi
  case ":$PATH:" in
    *":$_morloc_prefix/bin:"*) ;;
    *) printf '%s\n' "mim: warning: your shell startup files removed '$_morloc_prefix/bin' from PATH." \
         "mim: tools of environment '__ENV__' may be shadowed; 'mim run' runs without your startup files." >&2 ;;
  esac
fi
unset _morloc_prefix"#;

/// Write the prompt-tagging rcfile and the default startup file `bashrc` into
/// `dir`, returning the rcfile's path. Best-effort: on failure the shell just
/// launches without the env tag.
pub(crate) fn write_shell_rcfile(
    dir: &std::path::Path,
    env_name: &str,
    bashrc: &str,
) -> Option<std::path::PathBuf> {
    std::fs::write(dir.join(DEFAULT_BASHRC_NAME), bashrc).ok()?;
    let path = dir.join(SHELLRC_NAME);
    std::fs::write(&path, shell_rcfile_body(env_name)).ok()?;
    Some(path)
}

/// Body of the per-launch bash rcfile for `env_name`. It first sources the
/// standard bash init (so the user's dotfiles fully apply; with no `~/.bashrc`
/// the default startup file next to the rcfile runs instead), then installs a
/// `PROMPT_COMMAND` hook that prepends a bold-orange `(<env>)` tag to `PS1`.
/// The hook (rather than a one-shot `PS1=` prepend) is what keeps the tag
/// visible when the user's own prompt is regenerated on every render by a
/// `PROMPT_COMMAND` or a framework like starship -- such a prompt rewrites
/// `PS1` wholesale each time, so a startup-only prepend never survives to the
/// first draw. The hook re-applies the tag after the user's hooks and is
/// guarded to prepend only when absent, so it neither accumulates on a static
/// prompt nor is lost on a dynamic one. Nothing the user owns is written; this
/// file is generated fresh each launch. Bash-only; other shells launch without it.
fn shell_rcfile_body(env_name: &str) -> String {
    // \033[1;38;5;208m = bold orange (256-colour); \[ \] wrap the non-printing
    // bytes so bash computes the prompt width correctly. A raw string keeps the
    // backslashes verbatim on their way into the file (and thus into PS1).
    // Appending to PROMPT_COMMAND respects both its scalar and (bash 5.1+) array
    // forms so an existing user hook is preserved and still runs first.
    let template = r#"# mim: interactive shell for environment '__ENV__'.
# Generated per launch -- NOT your ~/.bashrc. Sources the standard bash init so
# your dotfiles apply (without a ~/.bashrc, mim's default next to this file),
# then installs a PROMPT_COMMAND hook that tags PS1.
__MORLOC_CAPTURE__
MIM_ENV_NAME='__ENV__'
if [ -r /etc/bash.bashrc ]; then . /etc/bash.bashrc; fi
if [ -r "$HOME/.bashrc" ]; then
  . "$HOME/.bashrc"
elif [ -r "${BASH_SOURCE[0]%/*}/__DEFAULT__" ]; then
  . "${BASH_SOURCE[0]%/*}/__DEFAULT__"
fi
__MORLOC_CHECK__
__morloc_prompt_tag() {
  case "$PS1" in
    *'(__ENV__)'*) ;;
    *) PS1='\[\033[1;38;5;208m\](__ENV__)\[\033[0m\] '"$PS1" ;;
  esac
}
_morloc_pc="$(declare -p PROMPT_COMMAND 2>/dev/null)"
if [[ "$_morloc_pc" == "declare -a"* ]]; then
  PROMPT_COMMAND+=(__morloc_prompt_tag)
else
  PROMPT_COMMAND="${PROMPT_COMMAND:+$PROMPT_COMMAND$'\n'}__morloc_prompt_tag"
fi
unset _morloc_pc
"#;
    template
        .replace("__MORLOC_CAPTURE__", SHELL_PREFIX_CAPTURE)
        .replace("__MORLOC_CHECK__", SHELL_PREFIX_CHECK)
        .replace("__DEFAULT__", DEFAULT_BASHRC_NAME)
        .replace("__ENV__", env_name)
}

/// Write the zsh wrapper `ZDOTDIR` into `dir`, returning its path. The `.zshenv`
/// chains the user's real `.zshenv`; the `.zshrc` chains the user's real `.zshrc`
/// then installs a `precmd` hook that tags `PROMPT` and restores the real
/// `ZDOTDIR`. The hook (rather than a one-shot `PROMPT=` prepend) keeps the tag
/// visible under prompt frameworks that rebuild `PROMPT` from a `precmd` on every
/// render (starship, pure); appended to `precmd_functions` it runs after theirs,
/// and the guard prepends only when absent so it neither accumulates nor is lost.
fn write_zdotdir(dir: &std::path::Path, env_name: &str) -> Option<std::path::PathBuf> {
    let zdot = dir.join(ZDOTDIR_NAME);
    std::fs::create_dir_all(&zdot).ok()?;
    let zshenv = format!(
        "\
# mim: keep ZDOTDIR pointed here through .zshrc, but source the
# user's real zshenv so their environment still applies.
{SHELL_PREFIX_CAPTURE}
_morloc_real=\"${{MORLOC_REAL_ZDOTDIR:-$HOME}}\"
[ -r \"$_morloc_real/.zshenv\" ] && source \"$_morloc_real/.zshenv\"
"
    );
    // %F{208}/%f = orange foreground on/off; %B/%b = bold. zsh accounts for the
    // width of %-escapes itself, so no non-printing wrappers are needed.
    let zshrc = format!(
        "\
# mim: interactive zsh for environment '{env_name}'. Generated per launch -- NOT
# your ~/.zshrc. Sources your real zsh init, then installs a precmd prompt tag.
_morloc_real=\"${{MORLOC_REAL_ZDOTDIR:-$HOME}}\"
[ -r \"$_morloc_real/.zshrc\" ] && source \"$_morloc_real/.zshrc\"
{check}
_morloc_prompt_tag() {{
  case \"$PROMPT\" in
    *'({env_name})'*) ;;
    *) PROMPT=\"%B%F{{208}}({env_name})%f%b $PROMPT\" ;;
  esac
}}
precmd_functions+=(_morloc_prompt_tag)
export ZDOTDIR=\"$_morloc_real\"
unset MORLOC_REAL_ZDOTDIR _morloc_real
",
        check = SHELL_PREFIX_CHECK.replace("__ENV__", env_name),
    );
    std::fs::write(zdot.join(".zshenv"), zshenv).ok()?;
    std::fs::write(zdot.join(".zshrc"), zshrc).ok()?;
    Some(zdot)
}

/// Per-shell wiring to tag an interactive prompt with the env name without
/// touching the user's dotfiles. Returns extra CLI args and env vars for the
/// spawned shell (writing any wrapper files under `dir`). Supports bash and zsh
/// -- the dominant interactive shells; any other shell launches untagged.
pub(crate) fn shell_prompt_setup(
    shell_exe: &str,
    dir: &std::path::Path,
    env_name: &str,
) -> (Vec<String>, Vec<(String, String)>) {
    let shell = std::path::Path::new(shell_exe)
        .file_name()
        .and_then(|s| s.to_str());
    let wired = match shell {
        Some("bash") => write_shell_rcfile(
            dir,
            env_name,
            &default_bashrc(&cfg::config_dir(Scope::Local)),
        )
        .map(|rc| {
            (
                vec!["--rcfile".to_string(), rc.to_string_lossy().into_owned()],
                Vec::new(),
            )
        }),
        Some("zsh") => write_zdotdir(dir, env_name).map(|zdot| {
            // The user's current ZDOTDIR (or $HOME) is where their real zsh init
            // lives; pass it through so the wrapper can chain it.
            let real = std::env::var("ZDOTDIR")
                .or_else(|_| std::env::var("HOME"))
                .unwrap_or_default();
            (
                Vec::new(),
                vec![
                    ("ZDOTDIR".to_string(), zdot.to_string_lossy().into_owned()),
                    (crate::envvars::REAL_ZDOTDIR.to_string(), real),
                ],
            )
        }),
        _ => None,
    };
    // Any shell we do not tag (or a failed wrapper write) launches untagged.
    wired.unwrap_or_else(|| (Vec::new(), Vec::new()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn the_default_bashrc_is_seeded_for_editing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("morloc");
        assert_eq!(default_bashrc(&dir), DEFAULT_BASHRC);
        assert_eq!(fs::read_to_string(bashrc_path(&dir)).unwrap(), DEFAULT_BASHRC);
    }

    #[test]
    fn an_edited_default_bashrc_is_used() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(bashrc_path(tmp.path()), "PS1='custom> '\n").unwrap();
        assert_eq!(default_bashrc(tmp.path()), "PS1='custom> '\n");
    }

    #[test]
    fn editor_files_are_staged_at_their_image_paths() {
        let tmp = tempfile::tempdir().unwrap();
        stage_editor_files(tmp.path()).unwrap();
        for (rel, text) in EDITOR_FILES {
            let got = fs::read_to_string(tmp.path().join(EDITOR_CONTEXT_DIR).join(rel)).unwrap();
            assert_eq!(&got, text);
        }
    }

    #[test]
    fn editor_files_carry_both_morloc_syntaxes() {
        let has = |suffix: &str, needle: &str| {
            EDITOR_FILES.iter().any(|(rel, text)| rel.ends_with(suffix) && text.contains(needle))
        };
        assert!(has("nano/morloc.nanorc", "syntax morloc"));
        assert!(has("syntax/loc.vim", "b:current_syntax"));
        assert!(has("ftdetect/loc.vim", "filetype=loc"));
    }

    /// Start the generated rcfile as an interactive bash running `cmd`, with
    /// `bashrc` as `~/.bashrc` (none when `None`) and the built-in default
    /// startup file; returns (stdout, stderr).
    fn bash_startup(bashrc: Option<&str>, cmd: &str) -> (String, String) {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        if let Some(text) = bashrc {
            std::fs::write(home.join(".bashrc"), text).unwrap();
        }
        let rc = write_shell_rcfile(tmp.path(), "demo", DEFAULT_BASHRC).unwrap();
        let out = Command::new("bash")
            .arg("--rcfile")
            .arg(&rc)
            .arg("-i")
            .arg("-c")
            .arg(cmd)
            .env_clear()
            .env("HOME", &home)
            .env("CONDA_PREFIX", "/fake/prefix")
            .env("PATH", "/fake/prefix/bin:/usr/bin:/bin")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// Run the generated bash rcfile as an interactive shell whose `~/.bashrc`
    /// is `bashrc`, starting from a prefix whose `bin` leads `PATH`; returns
    /// stderr.
    fn bash_startup_stderr(bashrc: &str) -> String {
        bash_startup(Some(bashrc), "true").1
    }

    #[test]
    fn a_shell_without_a_bashrc_runs_the_default() {
        let (out, err) = bash_startup(None, "printf 'PS1=%s\\n' \"$PS1\"; alias ls");
        assert!(out.contains("morloc environment demo"), "{out}\n{err}");
        assert!(out.contains("ls --color=auto"), "{out}\n{err}");
        assert!(out.contains("PS1=") && out.contains("\\w"), "{out}\n{err}");
    }

    #[test]
    fn a_users_bashrc_replaces_the_default() {
        let (out, err) = bash_startup(Some("PS1='mine> '\n"), "printf 'PS1=%s\\n' \"$PS1\"");
        assert!(!out.contains("morloc environment"), "{out}\n{err}");
        assert!(out.contains("PS1=mine> "), "{out}\n{err}");
    }

    #[test]
    fn shell_warns_when_startup_files_drop_the_prefix_from_path() {
        let err = bash_startup_stderr("PATH=/usr/bin:/bin\n");
        assert!(err.contains("removed '/fake/prefix/bin' from PATH"), "{err}");
        assert!(err.contains("environment 'demo'"), "{err}");
    }

    #[test]
    fn shell_warns_when_startup_files_switch_conda_prefix() {
        let err = bash_startup_stderr("export CONDA_PREFIX=/other\n");
        assert!(err.contains("changed CONDA_PREFIX to '/other'"), "{err}");
    }

    #[test]
    fn shell_is_quiet_when_startup_files_keep_the_prefix() {
        let err = bash_startup_stderr("PATH=/home/u/bin:$PATH\n");
        assert!(!err.contains("mim: warning"), "{err}");
    }

    /// The zsh wrapper carries the same check; zsh may be absent off macOS.
    #[test]
    fn zsh_warns_when_startup_files_drop_the_prefix_from_path() {
        if Command::new("zsh").arg("-fc").arg("true").output().is_err() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(".zshrc"), "PATH=/usr/bin:/bin\n").unwrap();
        let zdot = write_zdotdir(tmp.path(), "demo").unwrap();
        let out = Command::new("zsh")
            .arg("-i")
            .arg("-c")
            .arg("true")
            .env_clear()
            .env("HOME", &home)
            .env("ZDOTDIR", &zdot)
            .env(crate::envvars::REAL_ZDOTDIR, &home)
            .env("CONDA_PREFIX", "/fake/prefix")
            .env("PATH", "/fake/prefix/bin:/usr/bin:/bin")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("removed '/fake/prefix/bin' from PATH"), "{err}");
    }
}
