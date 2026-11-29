//! Every environment variable mim sets, reads or removes. IFC-11: every name
//! here but those in [`MIM_ONLY`] is the compiler's, declared in its
//! `model/runtime/env.tsv`, and follows its parsing rules (ENV-3 booleans,
//! ENV-6 empty is unset).

pub const HOME: &str = "MORLOC_HOME";
pub const STATE: &str = "MORLOC_STATE";
pub const RUNTIME_DIR: &str = "MORLOC_RUNTIME_DIR";
pub const BIN_LINK: &str = "MORLOC_BIN_LINK";
pub const BIN_LINK_DIR: &str = "MORLOC_BIN_LINK_DIR";
pub const MCP_TOKEN: &str = "MORLOC_MCP_TOKEN";
pub const EVAL_AUTH: &str = "MORLOC_EVAL_AUTH";
pub const BRIDGE_SOCKET: &str = "MORLOC_BRIDGE_SOCKET";

pub const ENV: &str = "_MORLOC_ENV";
pub const IMMUTABLE: &str = "_MORLOC_IMMUTABLE";
pub const BUILD_HOOK: &str = "_MORLOC_BUILD_HOOK";
pub const BIN: &str = "_MORLOC_BIN";
pub const STRICT_CONDA: &str = "_MORLOC_STRICT_CONDA";
pub const INIT_INCREMENTAL: &str = "_MORLOC_INIT_INCREMENTAL";
pub const ENV_STORE: &str = "_MORLOC_ENV_STORE";
pub const PIXI: &str = "_MORLOC_PIXI";
pub const PIXI_DIR: &str = "_MORLOC_PIXI_DIR";
pub const ENV_CONTRACT: &str = "_MORLOC_ENV_CONTRACT";

pub const MIM_ENV: &str = "MORLOC_MIM_ENV";
pub const REAL_ZDOTDIR: &str = "MORLOC_REAL_ZDOTDIR";
pub const RELEASE_TAG: &str = "MORLOC_RELEASE_TAG";
pub const LANG_SUPPORT: &str = "MORLOC_LANG_SUPPORT";
pub const FHS_NIXPKGS: &str = "MORLOC_FHS_NIXPKGS";
pub const DEMOS_BASE: &str = "MORLOC_DEMOS_BASE";
pub const MIM_BLESS: &str = "MIM_BLESS";
pub const SKIP_COMPILER_TABLE: &str = "MIM_SKIP_COMPILER_TABLE";

/// The names only mim reads.
pub const MIM_ONLY: &[&str] =
    &[MIM_ENV, REAL_ZDOTDIR, RELEASE_TAG, LANG_SUPPORT, FHS_NIXPKGS, DEMOS_BASE, MIM_BLESS, SKIP_COMPILER_TABLE];

/// The shared names whose values are booleans.
pub const BOOLS: &[&str] = &[BIN_LINK, EVAL_AUTH, IMMUTABLE, STRICT_CONDA, INIT_INCREMENTAL];

/// The words mim writes for a boolean.
pub const ON: &str = "on";
pub const OFF: &str = "off";

/// ENV-3: unset or empty is `default`; `1 true yes on` and `0 false no off`,
/// in any case; anything else is an error naming the variable and the value.
pub fn parse_bool(name: &str, value: Option<&str>, default: bool) -> Result<bool, String> {
    let v = match value {
        None | Some("") => return Ok(default),
        Some(v) => v,
    };
    match v.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(format!(
            "{name}={v} is not a boolean; use one of 1 true yes on, or 0 false no off"
        )),
    }
}

/// [`parse_bool`] on this process's value of `name`.
pub fn bool_var(name: &str, default: bool) -> Result<bool, String> {
    parse_bool(name, std::env::var(name).ok().as_deref(), default)
}

/// ENV-6: this process's value of `name`, an empty value counting as unset.
pub fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every name this module declares, read from its own source, so a new
    /// constant cannot be left out of the checks.
    fn declared_names() -> Vec<String> {
        include_str!("envvars.rs")
            .lines()
            .filter_map(|l| l.strip_prefix("pub const ")?.split_once(": &str = \""))
            .map(|(_, rest)| rest.trim_end_matches("\";").to_string())
            .filter(|v| v.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
            .collect()
    }

    fn shared_names() -> Vec<String> {
        declared_names().into_iter().filter(|n| !MIM_ONLY.contains(&n.as_str())).collect()
    }

    /// ENV-3: the compiler's four words each way, in any case.
    #[test]
    fn a_boolean_mim_reads_takes_the_compilers_words() {
        for t in ["1", "true", "YES", "On"] {
            assert_eq!(parse_bool("X", Some(t), false), Ok(true), "{t}");
        }
        for f in ["0", "False", "no", "OFF"] {
            assert_eq!(parse_bool("X", Some(f), true), Ok(false), "{f}");
        }
        assert_eq!(parse_bool("X", None, true), Ok(true));
        assert_eq!(parse_bool("X", Some(""), false), Ok(false));
        let err = parse_bool(IMMUTABLE, Some("2"), false).unwrap_err();
        assert!(err.contains(IMMUTABLE) && err.contains('2'), "{err}");
    }

    /// The booleans mim writes are words the compiler accepts.
    #[test]
    fn the_booleans_mim_writes_are_compiler_words() {
        assert_eq!(parse_bool("X", Some(ON), false), Ok(true));
        assert_eq!(parse_bool("X", Some(OFF), true), Ok(false));
    }

    /// IFC-11: every name mim shares with the compiler is declared in the
    /// compiler's env.tsv under that name, and is a `bool` there exactly when
    /// mim treats it as one. The table is found in the workspace checkout;
    /// outside the workspace the test is skipped.
    #[test]
    fn every_shared_variable_is_declared_by_the_compiler() {
        let tsv = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../compiler/morloc/model/runtime/env.tsv");
        let Ok(text) = std::fs::read_to_string(&tsv) else {
            let skip = bool_var(SKIP_COMPILER_TABLE, false).unwrap_or_else(|e| panic!("{e}"));
            assert!(skip, "no compiler env.tsv at {}; outside the workspace set {SKIP_COMPILER_TABLE}=1", tsv.display());
            eprintln!("skipped: no compiler env.tsv at {} and {SKIP_COMPILER_TABLE} is set", tsv.display());
            return;
        };
        let kinds: Vec<(&str, &str)> = text
            .lines()
            .skip(1)
            .filter_map(|l| {
                let mut cols = l.split('\t');
                Some((cols.next()?, cols.next()?))
            })
            .collect();
        let shared = shared_names();
        assert!(shared.iter().any(|n| n == HOME) && shared.iter().any(|n| n == PIXI_DIR), "{shared:?}");
        for name in &shared {
            let kind = kinds.iter().find(|(n, _)| n == name).map(|(_, k)| *k);
            let Some(kind) = kind else {
                panic!("{name} is not declared in {}", tsv.display());
            };
            assert_eq!(kind == "bool", BOOLS.contains(&name.as_str()), "{name} is a {kind} in {}", tsv.display());
        }
    }

    /// The mim-only names and the booleans are names this module declares.
    #[test]
    fn the_name_lists_hold_declared_names() {
        let names = declared_names();
        for n in MIM_ONLY.iter().chain(BOOLS) {
            assert!(names.iter().any(|d| d == n), "{n}");
        }
        assert!(BOOLS.iter().all(|b| !MIM_ONLY.contains(b)));
    }
}
