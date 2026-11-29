//! Golden tests of the command line: help text and what each argv parses to.

use super::*;
use crate::testsupport::golden;

fn rendered_help(cmd: &mut clap::Command) -> String {
    format!("==== -h\n{}\n==== --help\n{}", cmd.render_help(), cmd.render_long_help())
}

fn help_pages(cmd: &clap::Command, path: &str, out: &mut Vec<(String, String)>) {
    for sub in cmd.get_subcommands() {
        if sub.get_name() == "help" {
            continue;
        }
        let name = format!("{path}-{}", sub.get_name());
        out.push((name.clone(), rendered_help(&mut sub.clone())));
        help_pages(sub, &name, out);
    }
}

#[test]
fn help_text_is_unchanged() {
    let mut root = Cli::command().help_template(build_help_template());
    root.build();
    let mut pages = vec![("mim".to_string(), rendered_help(&mut root.clone()))];
    help_pages(&root, "mim", &mut pages);
    let mut index = String::new();
    for (name, text) in &pages {
        golden(&format!("help/{name}.txt"), text);
        index.push_str(name);
        index.push('\n');
    }
    golden("help/INDEX", &index);
}

const PARSE_CORPUS: &[&str] = &[
    "mim",
    "mim --version",
    "mim -v --json ls",
    "mim new",
    "mim new ml",
    "mim new ml --lang py --lang r=4.4 --morloc-version 0.77.0 --engine podman --system --set-default",
    "mim new --engine none --conda-packages-file c.txt --modules-file a.txt --modules-file b.txt --no-default-modules",
    "mim new --engine apptainer",
    "mim new --engine singularity",
    "mim new --engine docker --base light --arch arm64 --shm-size 2g --cert-bundle ca.pem",
    "mim new --dotfiles d --mount-home h",
    "mim new --mount-home ~/proj --no-init --flagfile f.yaml -x --gpus=all -x --cap-add=SYS_PTRACE",
    "mim new --dev ~/src/morloc",
    "mim new --local-runtime /opt/rt",
    "mim new --local-runtime /opt/rt --morloc-version 0.77.0",
    "mim new --local-runtime /opt/rt --dev x",
    "mim new --wizard",
    "mim new --wizard --non-interactive",
    "mim new --engine bogus",
    "mim run -- morloc make -o foo foo.loc",
    "mim run --env ml --env-var A=1 --env-var B=2 --env-file e.env -x --gpus=all --flagfile f.yaml --slurm-bridge -- ls -l",
    "mim run ls -l",
    "mim shell",
    "mim shell --env ml --env-var A=1 -x --privileged",
    "mim rm a b --system",
    "mim nuke --system --images --yes",
    "mim ls --system",
    "mim ls --local",
    "mim info ml --system --packages",
    "mim doctor --env ml --system --deep --strict --slurm",
    "mim doctor --system",
    "mim update --env ml --morloc-version 0.77.0 --reinit --ignore-module-compat -x --network=host",
    "mim update --latest",
    "mim update --latest --morloc-version 0.77.0",
    "mim modify --env ml --env-name ml2 --lang py --system-packages-file s.txt --conda-packages-file c.txt",
    "mim modify --no-lang --no-system-packages-file --no-conda-packages-file --no-modules-file a --no-dotfiles",
    "mim modify --no-mount-home --no-shm-size --no-flagfile --no-cert-bundle --base heavy",
    "mim modify --modules-file a.txt --dotfiles d --shm-size 1g --flagfile f.yaml --cert-bundle ca.pem",
    "mim modify --mount-home ~/x",
    "mim modify --set-default --system",
    "mim modify --unset-default",
    "mim modify --set-default --unset-default",
    "mim modify --lang py --no-lang",
    "mim modify --dotfiles d --mount-home h",
    "mim start",
    "mim start --env ml --mcp prog --auth-token t --expose --allow-plaintext --allow-no-auth --unsafe --eval-allow-no-auth",
    "mim start -p 8080 --env-var A=1 --env-file e.env -x --gpus=all --flagfile f.yaml --force --advertise-host h.example",
    "mim start -p 8080:9090",
    "mim start -p 0",
    "mim start -p 8080 -p 9090",
    "mim stop --env ml --forget",
    "mim logs --env ml -f",
    "mim freeze --env ml -t img:1 --save out.tar --slim --force",
    "mim eval '1 + 2' --env ml -p 8080 --auth-token t",
    "mim eval -1",
    "mim install ./foo.loc --env ml -x --network=host --flagfile f.yaml",
    "mim demos --list --tag t --morloc-version 0.77.0 --force",
    "mim view",
    "mim view --env ml",
    "mim view add mod --as mcp,api --env ml",
    "mim view add mod",
    "mim view rm mod --env ml",
    "mim view list --env ml",
    "mim view eval --allow a,b --env ml",
    "mim view eval --off",
    "mim view eval --off --allow a",
    "mim env prefix --env ml --lang r",
    "mim clean ml --system -c -u --dry-run",
    "mim status",
    "mim sync --name k --spec /p/envspec.json --root /p --installed",
    "mim sync --name k --spec /p/envspec.json",
    "mim sync --spec /p/envspec.json",
    "mim spec",
];

/// The argv of a corpus line: whitespace-split, with single quotes grouping.
fn corpus_argv(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut any = false;
    for c in line.chars() {
        match c {
            '\'' => {
                quoted = !quoted;
                any = true;
            }
            ' ' if !quoted => {
                if any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(cur);
    }
    out
}

/// DEP-1, IFC-8: the build hook's command line is pinned here along with
/// every other parse.
#[test]
fn parse_results_are_unchanged() {
    let mut out = String::new();
    for line in PARSE_CORPUS {
        out.push_str("$ ");
        out.push_str(line);
        out.push('\n');
        match Cli::try_parse_from(corpus_argv(line)) {
            Ok(cli) => out.push_str(&format!("{cli:#?}\n")),
            Err(e) => out.push_str(&format!("error: {:?}\n", e.kind())),
        }
        out.push('\n');
    }
    golden("parse.txt", &out);
}

/// The root help's command list is written out by hand, in sections; every
/// command a user can run is in it, and nothing else is.
#[test]
fn the_root_help_lists_every_command() {
    let template = build_help_template();
    let plain: String = {
        let mut out = String::new();
        let mut chars = template.chars();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                for c in chars.by_ref() {
                    if c == 'm' {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    };
    let listed: Vec<&str> = plain.lines().filter_map(|l| l.strip_prefix("  ")?.split_whitespace().next()).collect();
    let missing: Vec<String> = Cli::command()
        .get_subcommands()
        .filter(|c| !c.is_hide_set() && c.get_name() != "help")
        .map(|c| c.get_name().to_string())
        .filter(|n| !listed.contains(&n.as_str()))
        .collect();
    assert!(missing.is_empty(), "not in the root help: {missing:?}");
    let root = Cli::command();
    let stale: Vec<&&str> = listed.iter().filter(|n| root.find_subcommand(n).is_none()).collect();
    assert!(stale.is_empty(), "in the root help but not a command: {stale:?}");
}

/// SERVE-2: `--off` turns eval off; an allow-list with it would be dropped.
#[test]
fn eval_off_takes_no_allow_list() {
    let err = Cli::try_parse_from(["mim", "view", "eval", "--off", "--allow", "a"]).unwrap_err();
    assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
}
