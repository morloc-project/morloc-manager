mod arch;
mod bridge;
mod cert;
mod changing;
mod clean;
mod cli;
mod config;
mod container;
mod creating;
mod demos;
mod doctor;
mod dockerfile;
mod dotfiles;
mod envagent;
mod envvars;
mod envlock;
mod environment;
mod envinfo;
mod error;
mod fhs;
mod freeze;
mod hostprobe;
mod inputs;
mod localdeps;
mod materialize;
mod paths;
mod prompt;
mod provision;
mod refusal;
mod requirements;
mod runtime_source;
mod runner;
mod selinux;
mod serve;
mod shellinit;
mod types;
#[cfg(test)]
mod testsupport;
#[cfg(test)]
mod layering_tests;
#[cfg(test)]
mod test_fixtures;

// The dependency-resolution kernel (envspec/pixi/constraint/langsupport) lives in
// the shared `morloc-deps` crate; re-export it so existing `crate::<mod>` paths
// resolve unchanged.
pub(crate) use morloc_deps::{casefold, constraint, envspec, envstore, langsupport, layout, pixi};

fn main() -> std::process::ExitCode {
    cli::main()
}
