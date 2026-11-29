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
    run_with(args, |_| {})
}

/// `run`, after `setup` has populated the fresh home.
fn run_with(args: &[&str], setup: impl FnOnce(&std::path::Path)) -> (i32, String, String) {
    let home = tempfile::tempdir().unwrap();
    setup(home.path());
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

/// A `run` whose command has flags of its own needs `--` before them; the
/// hint says so wherever `run` sits after mim's own flags.
#[test]
fn a_run_without_its_separator_is_told_to_add_one() {
    for (args, hint) in [
        (&["run", "ls", "-l"][..], "mim run -- ls -l"),
        (&["-v", "run", "ls", "-l"], "mim -v run -- ls -l"),
        (&["--json", "-v", "run", "--env", "e", "ls", "-l"], "mim --json -v run --env e -- ls -l"),
    ] {
        let (code, _, stderr) = run(args);
        assert_eq!(code, 2, "{args:?}");
        assert!(stderr.contains(hint), "{args:?}: {stderr}");
    }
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

/// A native environment named `n` that was never built.
fn unbuilt_native_env(home: &std::path::Path) {
    let dir = home.join("config/morloc/environments/n");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("env.yaml"), "name: n\nengine: native\nbase_image: none\n").unwrap();
    std::fs::write(dir.join("id"), "000000000000006e").unwrap();
    std::fs::create_dir_all(home.join("data/morloc/environments/000000000000006e")).unwrap();
}

/// A failed check is reported once: the report is the output and the
/// failure is the exit status, so `--json` prints one document.
#[test]
fn a_failing_doctor_prints_its_report_and_nothing_more() {
    let (code, stdout, _) = run_with(&["--json", "doctor", "--env", "n"], unbuilt_native_env);
    assert_eq!(code, 1, "{stdout}");
    let doc: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    assert!(doc["summary"]["errors"].as_u64().is_some_and(|n| n > 0), "{stdout}");

    let (code, stdout, stderr) = run_with(&["doctor", "--env", "n"], unbuilt_native_env);
    assert_eq!(code, 1, "{stdout}");
    assert!(stdout.contains("errors"), "{stdout}");
    assert_eq!(stderr, "", "the summary line already says how many checks failed");
}

/// Two unbuilt environments, a native `n` and a podman `c`.
fn info_fixtures(home: &std::path::Path) {
    for (name, yaml) in [
        ("n", "name: n\nengine: native\nbase_image: none\n"),
        ("c", "name: c\nengine: podman\nbase_image: docker.io/library/ubuntu:24.04\nmorloc_version: 0.98.1\n"),
        (
            "a",
            "name: a\nengine: apptainer\nbase_image: docker.io/library/ubuntu:24.04\nmorloc_version: 0.98.1\n\
             built_image: morloc-env-a:1\nbase_sif: /nonexistent/base.sif\nlayered_sif: /nonexistent/layered.sif\n\
             singularity_def: 'Bootstrap: localimage'\ndockerfile: 'FROM x'\n",
        ),
        (
            "d",
            "name: d\nengine: docker\nbase_image: docker.io/library/debian:12\nmorloc_version: 0.97.0\n\
             built_image: morloc-env-d:2\nmount_home: /nonexistent/home\nsystem_packages: [curl, git]\n\
             conda_packages: [jq]\ncert_bundle: /nonexistent/ca.pem\ncert_fingerprints: [ab12]\n\
             dev: {source: /nonexistent/morloc}\n",
        ),
    ] {
        let dir = home.join("config/morloc/environments").join(name);
        let id = format!("{:016x}", name.as_bytes()[0]);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("env.yaml"), yaml).unwrap();
        std::fs::write(dir.join("id"), &id).unwrap();
        std::fs::create_dir_all(home.join("data/morloc/environments").join(id)).unwrap();
    }
    std::fs::write(
        home.join("config/morloc/environments/d/env.flags.yaml"),
        "run:\n  all: [--ipc=host]\n  podman: [--userns=keep-id]\nstart:\n  docker: [--init]\n",
    )
    .unwrap();
}

/// `mim info` of each kind of environment, as text and as JSON. What depends
/// on the machine running the test is masked: its architecture and the path
/// of this binary. The overview, which reads the system scope, is not here.
#[test]
fn info_output_is_unchanged() {
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        a => a,
    };
    let exe = env!("CARGO_BIN_EXE_mim");
    let cases: &[&[&str]] = &[
        &["info", "n"],
        &["--json", "info", "n"],
        &["info", "c"],
        &["--json", "info", "c"],
        &["info", "a"],
        &["--json", "info", "a"],
        &["info", "d"],
        &["--json", "info", "d"],
        &["info", "c", "--packages"],
        &["--json", "info", "c", "--packages"],
    ];
    let mut out = String::new();
    for args in cases {
        let (code, stdout, stderr) = run_with(args, info_fixtures);
        let masked: String = stdout
            .replace(exe, "$MIM")
            .lines()
            .map(|l| format!("{}\n", l.replace(arch, "$ARCH")))
            .collect();
        out.push_str(&format!("$ mim {}\nexit: {code}\n--- stdout\n{masked}--- stderr\n{stderr}\n", args.join(" ")));
    }
    testsupport::golden("cli/info.txt", &out);
}

/// `mim doctor` of an unbuilt native and podman environment, as text and
/// JSON, on a host with no engine; what depends on the machine is masked as
/// in `info_output_is_unchanged`.
#[test]
fn doctor_output_is_unchanged() {
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        a => a,
    };
    let exe = env!("CARGO_BIN_EXE_mim");
    let cases: &[&[&str]] = &[
        &["doctor", "--env", "n"],
        &["--json", "doctor", "--env", "n"],
        &["doctor", "--env", "c"],
        &["--json", "doctor", "--env", "c"],
        &["doctor", "--env", "d", "--strict"],
    ];
    let mut out = String::new();
    for args in cases {
        let (code, stdout, stderr) = run_with(args, info_fixtures);
        let masked: String =
            stdout.replace(exe, "$MIM").lines().map(|l| format!("{}\n", l.replace(arch, "$ARCH"))).collect();
        out.push_str(&format!("$ mim {}\nexit: {code}\n--- stdout\n{masked}--- stderr\n{stderr}\n", args.join(" ")));
    }
    testsupport::golden("cli/doctor.txt", &out);
}
