//! Central definition of the cross-repo contract schema versions.
//!
//! Every schema version this build produces or accepts is defined HERE, once, and
//! referenced everywhere else, so a version can never drift between its definition
//! and a check. The morloc compiler holds the matching values in `Morloc.Version`;
//! the conformance test guards the two sides against drift.

/// `envspec.json` `envspec_version` (integer): the schema version this build
/// produces (via `EnvSpec::from_languages`) and the newest it accepts (via
/// `EnvSpec::from_json`). v2 adds the `local` package source (local
/// filesystem-path dependencies) and makes `source` a discriminated tag. v3
/// adds `tools`, the conda packages whose executables a program runs.
pub const ENVSPEC_VERSION: u32 = 3;

/// The oldest `envspec_version` this build accepts. A v2 spec reads as a v3
/// spec with no tools, so environments holding v2 specs keep solving.
pub const ENVSPEC_MIN_VERSION: u32 = 2;

/// `morloc lang-support` `schema_version` major/minor (semver "MAJOR.MINOR").
/// A new language or field is a MINOR bump (older consumers ignore what they do
/// not know); a breaking change is a MAJOR bump. Consumers accept iff MAJOR
/// matches.
pub const LANG_SCHEMA_MAJOR: u32 = 1;
pub const LANG_SCHEMA_MINOR: u32 = 0;

/// The `schema_version` string, e.g. "1.0", derived from the numeric parts so the
/// string and the MAJOR check can never disagree.
pub fn lang_schema_version() -> String {
    format!("{LANG_SCHEMA_MAJOR}.{LANG_SCHEMA_MINOR}")
}

/// `morloc-release-manifest.json` `schema` (integer): the one manifest schema
/// this build reads (IFC-6).
pub const MANIFEST_SCHEMA: u32 = 2;

/// The morloc C ABI version this build expects. Not checked: libmorloc is built
/// from the compiler's own source at `morloc init`, so a runtime is
/// ABI-coherent by construction.
pub const ABI_VERSION: u32 = 1;

/// `morloc versions` `env_version` major/minor (semver "MAJOR.MINOR"): the
/// environment variables the compiler and mim share (compiler spec ENV-10). A
/// new variable is a MINOR bump; a rename, removal or change of kind is a MAJOR
/// bump. mim accepts a compiler iff MAJOR matches.
pub const ENV_MAJOR: u32 = 1;
pub const ENV_MINOR: u32 = 0;

/// The `env_version` string, e.g. "1.0".
pub fn env_version() -> String {
    format!("{ENV_MAJOR}.{ENV_MINOR}")
}
