//! Dependency-resolution kernel: environment-spec parsing, constraint
//! intersection, the language-support table, and pixi manifest rendering.
//!
//! Shared by `mim` the manager and `mim sync`/`clean`/`spec` (the
//! in-env agent). The kernel is agnostic to how an environment is located; the
//! caller supplies concrete paths. Its error type is `DepsError`; a consumer
//! converts it into its own error at the crate boundary.

pub mod abi;
pub mod ambient;
pub mod casefold;
pub mod cert;
pub mod constraint;
// envspec/langsupport deserialize the compiler's JSON contracts in full; not
// every schema field is consumed yet (e.g. module pins, cpp std, default
// versions), so unused-field warnings on those mirror types are expected.
#[allow(dead_code)]
pub mod envspec;
pub mod envvars;
pub mod envstore;
pub mod error;
#[allow(dead_code)]
pub mod langsupport;
pub mod layout;
pub mod pixi;
pub mod platform;
pub mod prune;
pub mod sandbox;
pub mod version;
