//! The `mim` binary as a user meets it: exit codes and what goes to stdout
//! and stderr, for the paths that are decided in `main` and need no engine.

#[allow(dead_code)]
#[path = "../src/testsupport.rs"]
mod testsupport;

use std::process::Command;

/// Run the binary with an emptied environment whose home and XDG roots are a
/// fresh tempdir and whose PATH is an empty directory, so nothing on the host
/// leaks in or is touched, and no container engine can be found.
fn run(args: &[&str]) -> (i32, String, String) {
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_mim"))
        .args(args)
        .env_clear()
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("PATH", home.path().join("bin"))
        .output()
        .unwrap();
    let text = |b: &[u8]| String::from_utf8_lossy(b).replace(&home.path().display().to_string(), "$HOME");
    (out.status.code().unwrap_or(-1), text(&out.stdout), text(&out.stderr))
}

fn transcript(cases: &[&[&str]]) -> String {
    let mut out = String::new();
    for args in cases {
        let (code, stdout, stderr) = run(args);
        out.push_str(&format!(
            "$ mim {}\nexit: {code}\n--- stdout\n{stdout}--- stderr\n{stderr}\n",
            args.join(" ")
        ));
    }
    out
}

#[test]
fn version_prints_the_crate_version() {
    let (code, stdout, stderr) = run(&["--version"]);
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (0, &*format!("mim {}\n", env!("CARGO_PKG_VERSION")), ""));
}

#[test]
fn main_paths_are_unchanged() {
    let cases: &[&[&str]] = &[
        &[],
        &["--json", "new"],
        &["--json", "view", "add", "m", "--as", "mcp"],
        &["run", "ls", "-l"],
        &["-v", "run", "ls", "-l"],
        &["info", "no-such-env-mim-cli-test"],
        &["--json", "info", "no-such-env-mim-cli-test"],
        &["new", "--shm-size", "lots"],
        &["bogus"],
    ];
    testsupport::golden("cli/main.txt", &transcript(cases));
}

/// DEP-1, IFC-8: the build hook writes nothing to stdout and fails when it
/// cannot run, so a broken hook fails the build that called it.
#[test]
fn sync_outside_an_environment_fails_quietly_on_stdout() {
    let (code, stdout, stderr) = run(&["sync", "--name", "k", "--spec", "/nonexistent/envspec.json"]);
    assert_ne!(code, 0);
    assert_eq!(stdout, "");
    assert!(!stderr.is_empty());
}
