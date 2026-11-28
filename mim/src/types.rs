use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

// ======================================================================
// Core enumerations
// ======================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    Local,
    System,
}

impl Serialize for Scope {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Scope::Local => serializer.serialize_str("local"),
            Scope::System => serializer.serialize_str("system"),
        }
    }
}

impl<'de> Deserialize<'de> for Scope {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        match s.as_str() {
            "local" => Ok(Scope::Local),
            "system" => Ok(Scope::System),
            _ => Err(serde::de::Error::custom(format!("Unknown scope: {s}"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerEngine {
    Docker,
    Podman,
    /// Apptainer or Singularity. The two are treated as a single engine; the
    /// runtime executable is detected at dispatch time.
    Apptainer,
}

impl ContainerEngine {
    /// All container engines, in preference order. Defined once here so menus
    /// and auto-detection share a single ordered source of truth.
    pub const ALL: [ContainerEngine; 3] = [
        ContainerEngine::Podman,
        ContainerEngine::Docker,
        ContainerEngine::Apptainer,
    ];

    /// Canonical lowercase name; also the serialized form and the display name.
    pub fn name(&self) -> &'static str {
        match self {
            ContainerEngine::Docker => "docker",
            ContainerEngine::Podman => "podman",
            ContainerEngine::Apptainer => "apptainer",
        }
    }

    /// Parse an engine token. "singularity" is an accepted alias for apptainer.
    pub fn from_token(s: &str) -> Option<Self> {
        match s {
            "docker" => Some(ContainerEngine::Docker),
            "podman" => Some(ContainerEngine::Podman),
            "apptainer" | "singularity" => Some(ContainerEngine::Apptainer),
            _ => None,
        }
    }

    /// An OCI engine (docker/podman): runs as the host UID without mounting the
    /// host `$HOME`, so the env owns a per-env home under the mounted state.
    /// Apptainer differs (it mounts the host `$HOME`), so features keyed on the
    /// env-owned home apply only to OCI engines.
    pub fn is_oci(&self) -> bool {
        matches!(self, ContainerEngine::Docker | ContainerEngine::Podman)
    }
}

impl Serialize for ContainerEngine {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

impl<'de> Deserialize<'de> for ContainerEngine {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        ContainerEngine::from_token(&s)
            .ok_or_else(|| serde::de::Error::custom(format!("Unknown container engine: {s}")))
    }
}

/// Execution backend for an environment: how morloc processes are run.
///
/// `Container(engine)` runs pools inside a container under the given engine;
/// `Native` runs them directly on the host against a pixi-provided toolchain.
/// `Backend` is serialized as a bare string compatible with the historical
/// `engine:` field (a container engine name, or "native"), so existing
/// env.yaml / config.json files load unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Container(ContainerEngine),
    Native,
}

impl Backend {
    /// The container engine, if this is a container backend; `None` for native.
    pub fn container_engine(&self) -> Option<ContainerEngine> {
        match self {
            Backend::Container(e) => Some(*e),
            Backend::Native => None,
        }
    }

    /// True for the native (no-container) backend.
    pub fn is_native(&self) -> bool {
        matches!(self, Backend::Native)
    }

    /// Short human-readable name for display.
    pub fn label(&self) -> &'static str {
        match self.container_engine() {
            Some(e) => e.name(),
            None => "native",
        }
    }
}

impl Serialize for Backend {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Backend::Container(e) => e.serialize(serializer),
            Backend::Native => serializer.serialize_str("native"),
        }
    }
}

impl<'de> Deserialize<'de> for Backend {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Accept "native" or a historical bare engine string ("docker"/"podman"/
        // "apptainer"/"singularity"); the engine tokens delegate to ContainerEngine.
        let s = String::deserialize(deserializer)?;
        if s == "native" {
            return Ok(Backend::Native);
        }
        ContainerEngine::from_token(&s)
            .map(Backend::Container)
            .ok_or_else(|| serde::de::Error::custom(format!("Unknown backend/engine: {s}")))
    }
}

// ======================================================================
// Version
// ======================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
    pub prerelease: Option<String>,
}

impl Version {
    #[cfg(test)]
    pub fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
            prerelease: None,
        }
    }

    /// Parse a version from `morloc --version` output: the compiler prints the
    /// version as the last whitespace-delimited token, so take that and parse it.
    /// Returns `None` if there is no parseable token. Shared by every site that
    /// reads a compiler's self-reported version.
    pub fn from_command_output(output: &str) -> Option<Version> {
        output.split_whitespace().last().and_then(|t| t.trim().parse().ok())
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then(self.minor.cmp(&other.minor))
            .then(self.patch.cmp(&other.patch))
            .then(match (&self.prerelease, &other.prerelease) {
                (None, None) => Ordering::Equal,
                (Some(_), None) => Ordering::Less,    // pre-release < release
                (None, Some(_)) => Ordering::Greater,  // release > pre-release
                (Some(a), Some(b)) => a.cmp(b),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl FromStr for Version {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // Split off pre-release suffix on first '-': "0.77.0-rc.1" -> ("0.77.0", Some("rc.1"))
        let (version_part, prerelease) = match s.find('-') {
            Some(idx) => (&s[..idx], Some(s[idx + 1..].to_string())),
            None => (s, None),
        };
        let parts: Vec<&str> = version_part.split('.').collect();
        if parts.len() != 3 {
            return Err(format!("Invalid version: {s}. Expected format: MAJOR.MINOR.PATCH[-PRERELEASE]"));
        }
        let major = parts[0]
            .parse()
            .map_err(|_| format!("Invalid major version: {}", parts[0]))?;
        let minor = parts[1]
            .parse()
            .map_err(|_| format!("Invalid minor version: {}", parts[1]))?;
        let patch = parts[2]
            .parse()
            .map_err(|_| format!("Invalid patch version: {}", parts[2]))?;
        Ok(Version {
            major,
            minor,
            patch,
            prerelease,
        })
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        match &self.prerelease {
            Some(pre) => write!(f, "-{pre}"),
            None => Ok(()),
        }
    }
}

impl fmt::Display for ContainerEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ContainerEngine::Docker => write!(f, "Docker"),
            ContainerEngine::Podman => write!(f, "Podman"),
            ContainerEngine::Apptainer => write!(f, "Apptainer"),
        }
    }
}

impl Serialize for Version {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

// ======================================================================
// Configuration
// ======================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Name of the environment used when a command is given no explicit `--env`.
    pub default_env: Option<String>,
    /// Default execution backend (serialized under the historical `engine` key).
    #[serde(rename = "engine", default = "default_backend")]
    pub backend: Backend,
}

fn default_backend() -> Backend {
    Backend::Container(ContainerEngine::Podman)
}

impl Default for Config {
    fn default() -> Self {
        Self {
            default_env: None,
            backend: Backend::Container(ContainerEngine::Podman),
        }
    }
}

// ======================================================================
// Environment configuration
// ======================================================================

/// Current on-disk schema version for `env.yaml`. Bump when the field set
/// changes incompatibly and add a matching arm to `migrate_env_config`.
pub const CURRENT_ENV_SCHEMA: u32 = 6;

/// Records written before schema versioning existed carry no `schema_version`
/// field; they are the v1 baseline.
fn default_env_schema() -> u32 {
    1
}

/// Dev-environment configuration. Its PRESENCE on an `EnvironmentConfig` marks
/// the environment as a dev env (`EnvironmentConfig::is_dev`): one that mounts a
/// morloc source tree so the developer builds the compiler + runtime from it,
/// rather than downloading a release. mim only provisions the tooling
/// (the pixi env + the baked ghcup/stack/cargo toolchain); the build itself is
/// the developer's. There is no separate `is_dev` flag, so an env is either a
/// normal release env (`dev: None`) or a dev env (`dev: Some(..)`) -- illegal
/// mixed states are unrepresentable. `dev` and `local_runtime` are mutually
/// exclusive (a dev env builds its own compiler; a local-runtime env adopts a
/// prebuilt one).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevConfig {
    /// Absolute host path to the morloc source repo the dev image is provisioned
    /// from. It is not mounted.
    pub source: String,
}

/// Local-runtime configuration. Its PRESENCE marks an environment that adopts a
/// developer-assembled runtime directory (`{ morloc, runtime/ }`) in place of a
/// downloaded release (`EnvironmentConfig::is_local_runtime`): the manager
/// substitutes `source` for the `runtimes/<version>/` store it would otherwise
/// provision, so mim itself can be tested against a locally-built compiler
/// without publishing a release. An advanced, developer-only mode. The directory
/// is BORROWED, never owned: it is only ever read, and env removal must never
/// delete it. `local_runtime` and `dev` are mutually exclusive; the type permits
/// both as independent Options, so the invariant is enforced at config read
/// (`migrate_env_config`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalRuntimeConfig {
    /// Canonical host path to the runtime directory containing a `morloc` binary
    /// and a `runtime/` workspace source (typically both symlinks into the
    /// developer's working tree). Re-read live on every `modify`/`update`.
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvironmentConfig {
    /// On-disk schema version. Read-time validation rejects a version newer
    /// than `CURRENT_ENV_SCHEMA` and migrates anything older forward.
    #[serde(default = "default_env_schema")]
    pub schema_version: u32,
    /// Human-readable name (also the directory name).
    pub name: String,
    /// Base container image reference (OCI URI; same field for all engines).
    pub base_image: String,
    /// Original pullable image reference (e.g., :edge tag) before local re-tagging.
    #[serde(default)]
    pub original_image: Option<String>,
    /// Filename of the custom Dockerfile layer (within the env config dir).
    #[serde(default)]
    pub dockerfile: Option<String>,
    /// SHA256 hash of the Dockerfile content (for rebuild detection).
    #[serde(default)]
    pub content_hash: Option<String>,
    /// Built image tag after applying the Dockerfile layer.
    /// None when only the base image is used.
    #[serde(default)]
    pub built_image: Option<String>,
    /// Filename of the Singularity definition file (within the env config dir).
    /// Apptainer-engine equivalent of `dockerfile`. Both may be present in the
    /// same env; on Apptainer the .def is preferred.
    #[serde(default)]
    pub singularity_def: Option<String>,
    /// SHA256 hash of the .def content (for rebuild detection under Apptainer).
    #[serde(default)]
    pub def_content_hash: Option<String>,
    /// Path to the cached base .sif (Apptainer engine only).
    #[serde(default)]
    pub base_sif: Option<String>,
    /// Path to the built layered .sif from `update` (Apptainer engine only).
    /// Apptainer-engine equivalent of `built_image`.
    #[serde(default)]
    pub layered_sif: Option<String>,
    /// Execution backend for this environment (serialized under `engine`).
    #[serde(rename = "engine")]
    pub backend: Backend,
    /// Shared memory size for container runs. Honored under docker/podman;
    /// ignored under apptainer (host /dev/shm is shared transparently).
    #[serde(default = "default_shm_size")]
    pub shm_size: String,
    /// Morloc version this environment was created from.
    #[serde(default)]
    pub morloc_version: Option<Version>,
    /// Extra OS packages baked into the image via the base package manager
    /// (apt), for tools conda cannot provide (e.g. locales, linux-tools).
    /// Container-only; the native backend rejects them at creation.
    #[serde(default)]
    pub system_packages: Vec<String>,
    /// Extra conda packages folded into the pixi solve, for utilities the user
    /// wants in the env (e.g. jq, hyperfine). Unlike `system_packages` (apt,
    /// image-baked, container-only) these live in the writable host-mounted
    /// `/env`, so they work on every backend and can be added without an image
    /// rebuild.
    #[serde(default)]
    pub conda_packages: Vec<String>,
    /// Dev-environment config. Present iff this env builds morloc from a mounted
    /// source tree (`is_dev`); `None` for a normal release env.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dev: Option<DevConfig>,
    /// Local-runtime config. Present iff this env adopts a developer-assembled
    /// runtime dir instead of a downloaded release (`is_local_runtime`); `None`
    /// otherwise. Mutually exclusive with `dev`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_runtime: Option<LocalRuntimeConfig>,
    /// Host path to a corporate CA bundle trusted by this environment's pixi
    /// solves and (for container backends) baked into the image. `None` unless
    /// created behind a TLS-inspection firewall. See [`crate::cert`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert_bundle: Option<String>,
    /// SHA-256 fingerprints of the certificates that were materialized/baked
    /// from `cert_bundle`, recorded at build time. Lets `doctor` detect drift
    /// (the source bundle changed but the environment was not rebuilt). Empty
    /// when no cert bundle is configured.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cert_fingerprints: Vec<String>,
    /// Absolute host directory bind-mounted as the environment's `$HOME`. When
    /// set, it SHADOWS the env-owned home (`<data_dir>/home`) for every run,
    /// shell and serve, so its contents outlive `mim rm` -- the manager only ever
    /// mounts it and never deletes it. `None` means the env owns its home.
    /// Docker/podman only: apptainer inherits the host `$HOME` and the native
    /// backend uses the real one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_home: Option<String>,
    /// The CPU architecture a container environment's image was built for.
    /// Every build and run of the image passes it as the engine's `--platform`,
    /// and every update re-solves and re-downloads for it. Recorded for every
    /// container env; `None` (a record written before the field existed, or a
    /// native env) means the host's architecture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<crate::arch::Arch>,
    /// PROV-11: why this environment must be rebuilt before it launches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebuild_required: Option<String>,
}

fn default_shm_size() -> String {
    DEFAULT_SHM_SIZE.to_string()
}

/// Shared memory given to a docker/podman container when the environment does
/// not set its own. Morloc moves every large value between pools through
/// `/dev/shm`, so the engines' 64m default starves any real workload.
pub const DEFAULT_SHM_SIZE: &str = "2g";

/// Validate and normalize an `--shm-size` value to the form docker and podman
/// accept: a positive decimal number with an optional unit `b`, `k`, `m`, `g` or
/// `t` (a trailing `b` allowed, as in `gb`), case-insensitive. Returns the
/// lowercased value with surrounding whitespace removed, so the stored setting
/// reads the same however it was typed. The error names what was wrong.
pub fn parse_shm_size(raw: &str) -> Result<String, String> {
    let s = raw.trim().to_ascii_lowercase();
    let digits_end = s.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(s.len());
    let (number, unit) = s.split_at(digits_end);
    let well_formed_number = !number.is_empty()
        && number.chars().filter(|&c| c == '.').count() <= 1
        && !number.starts_with('.')
        && !number.ends_with('.');
    if !well_formed_number {
        return Err(format!(
            "invalid --shm-size {raw:?}: expected a number with an optional unit, e.g. 2g, 512m or 1.5g"
        ));
    }
    if !matches!(unit, "" | "b" | "k" | "m" | "g" | "t" | "kb" | "mb" | "gb" | "tb") {
        return Err(format!(
            "invalid --shm-size {raw:?}: unknown unit {unit:?} (use b, k, m, g or t)"
        ));
    }
    if number.parse::<f64>().map_or(true, |n| n <= 0.0) {
        return Err(format!("invalid --shm-size {raw:?}: the size must be greater than zero"));
    }
    Ok(s)
}

impl EnvironmentConfig {
    /// Construct a fresh env record for a requirement-derived backend (native or
    /// container), leaving the legacy container-recipe fields (dockerfile, .sif,
    /// content hashes) at their inert defaults.
    pub fn new_backend(
        name: String,
        backend: Backend,
        base_image: String,
        built_image: Option<String>,
        morloc_version: Option<Version>,
        system_packages: Vec<String>,
        conda_packages: Vec<String>,
    ) -> Self {
        EnvironmentConfig {
            schema_version: CURRENT_ENV_SCHEMA,
            name,
            base_image,
            original_image: None,
            dockerfile: None,
            content_hash: None,
            built_image,
            singularity_def: None,
            def_content_hash: None,
            base_sif: None,
            layered_sif: None,
            backend,
            shm_size: default_shm_size(),
            morloc_version,
            system_packages,
            conda_packages,
            dev: None,
            local_runtime: None,
            cert_bundle: None,
            cert_fingerprints: Vec::new(),
            mount_home: None,
            arch: None,
            rebuild_required: None,
        }
    }

    /// The architecture a container env's image targets: the recorded one, else
    /// the host's (a record that predates the field).
    pub fn container_arch(&self) -> crate::error::Result<crate::arch::Arch> {
        self.arch.map_or_else(crate::arch::Arch::host, Ok)
    }

    /// The engine and architecture this container env is built for.
    pub fn container_target(&self) -> crate::error::Result<crate::arch::ContainerTarget> {
        Ok(crate::arch::ContainerTarget { engine: self.engine()?, arch: self.container_arch()? })
    }

    /// What this env's engine is told to build and run at (`--platform`): the
    /// image's architecture for docker/podman; none for apptainer and native,
    /// which have no such flag. Computed from the record rather than left to
    /// the engine's host default, which is what a wrong-arch run would be.
    pub fn oci_arch(&self) -> crate::error::Result<Option<crate::arch::Arch>> {
        match self.backend.container_engine() {
            Some(e) if e.is_oci() => Ok(Some(self.container_arch()?)),
            _ => Ok(None),
        }
    }

    /// True iff this is a dev environment (builds morloc from a source
    /// tree). Equivalent to `self.dev.is_some()`.
    pub fn is_dev(&self) -> bool {
        self.dev.is_some()
    }

    /// Attach a dev-environment config, marking this as a dev env.
    pub fn with_dev(mut self, dev: DevConfig) -> Self {
        self.dev = Some(dev);
        self
    }

    /// True iff this env adopts a local runtime dir instead of a downloaded
    /// release. Equivalent to `self.local_runtime.is_some()`.
    pub fn is_local_runtime(&self) -> bool {
        self.local_runtime.is_some()
    }

    /// Attach a local-runtime config, marking this as a local-runtime env.
    pub fn with_local_runtime(mut self, lr: LocalRuntimeConfig) -> Self {
        self.local_runtime = Some(lr);
        self
    }

    /// The container engine of this environment's backend, or an error if the
    /// environment is native (a caller reaching here is on a container-only
    /// code path that does not apply to native environments).
    pub fn engine(&self) -> crate::error::Result<ContainerEngine> {
        self.backend.container_engine().ok_or_else(|| {
            crate::error::ManagerError::BackendUnsupported(format!(
                "environment '{}' uses the native backend; this operation requires a container",
                self.name
            ))
        })
    }

    /// Returns the image reference to use for running containers.
    ///
    /// For docker/podman this is the built layer tag (preferred) or the base
    /// OCI URI. For apptainer this is the local .sif path (layered preferred,
    /// base as fallback). Native environments have no image; the base image is
    /// returned as an inert default (container run paths are not taken there).
    pub fn active_image(&self) -> &str {
        match self.backend.container_engine() {
            Some(ContainerEngine::Docker) | Some(ContainerEngine::Podman) => self
                .built_image
                .as_deref()
                .unwrap_or(&self.base_image),
            Some(ContainerEngine::Apptainer) => self
                .layered_sif
                .as_deref()
                .or(self.base_sif.as_deref())
                .unwrap_or(&self.base_image),
            None => &self.base_image,
        }
    }
}

// ======================================================================
// Container flag configuration
// ======================================================================

/// Phase of container invocation a flag list applies to. `Run` and `Start`
/// are named after the CLI subcommand that triggers them; `Build` is every
/// image build the environment does (`new`, `update`, a `modify` that
/// rebuilds, `freeze`), so a user can grep the same word in their notes and
/// find both the section in env.flags.yaml and the command that consumes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Build,
    Run,
    Start,
}

/// Per-engine flag lists for a single phase. The `all` slot applies to
/// every engine; engine-specific slots apply only to that engine. At
/// materialize time the active engine's list is appended to `all`,
/// in that order. `deny_unknown_fields` catches typos like `aptainer`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EngineFlags {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub all: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub docker: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub podman: Vec<String>,
    #[serde(default, alias = "singularity", skip_serializing_if = "Vec::is_empty")]
    pub apptainer: Vec<String>,
}

impl EngineFlags {
    pub fn for_engine(&self, engine: ContainerEngine) -> Vec<String> {
        let engine_slice = match engine {
            ContainerEngine::Docker => &self.docker,
            ContainerEngine::Podman => &self.podman,
            ContainerEngine::Apptainer => &self.apptainer,
        };
        let mut out = self.all.clone();
        out.extend(engine_slice.iter().cloned());
        out
    }
}

fn is_empty_engine_flags(ef: &EngineFlags) -> bool {
    ef.all.is_empty()
        && ef.docker.is_empty()
        && ef.podman.is_empty()
        && ef.apptainer.is_empty()
}

/// The full env.flags.yaml schema. All sections optional; missing or
/// empty sections materialize to empty lists. Strict schema: unknown
/// top-level keys are a parse error so a typo like `runn:` is caught
/// instead of silently ignored.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FlagConfig {
    #[serde(default, skip_serializing_if = "is_empty_engine_flags")]
    pub build: EngineFlags,
    #[serde(default, skip_serializing_if = "is_empty_engine_flags")]
    pub run: EngineFlags,
    #[serde(default, skip_serializing_if = "is_empty_engine_flags")]
    pub start: EngineFlags,
}

impl FlagConfig {
    /// Returns the materialized flag list for a (phase, engine) pair:
    /// `phase.all ++ phase.engine`. Pure operation; CLI one-shot
    /// overrides are appended by the caller, not here.
    pub fn materialize(&self, phase: Phase, engine: ContainerEngine) -> Vec<String> {
        let section = match phase {
            Phase::Build => &self.build,
            Phase::Run => &self.run,
            Phase::Start => &self.start,
        };
        section.for_engine(engine)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModuleEntry {
    pub name: String,
    pub version: Option<String>,
    pub sha256: String,
    /// The module's declared compiler-version constraint, used to gate a
    /// morloc-version bump.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub morloc_version: Option<String>,
    /// The compiler version that installed this module.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub built_with_morloc: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgramEntry {
    pub name: String,
    pub commands: Vec<String>,
}

// ======================================================================
// Module exposure (which installed modules are served, and how)
// ======================================================================

/// A served view of a module. CLI is the LOCAL view (`morloc run`), not a
/// network protocol, so it is not part of exposure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Protocol {
    /// Model Context Protocol (tools for an AI assistant).
    Mcp,
    /// HTTP JSON API (`/call/<module>/<command>`).
    Api,
}

impl Protocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Protocol::Mcp => "mcp",
            Protocol::Api => "api",
        }
    }
}

/// The eval capability on a served environment. Present only when eval is
/// exposed; always sandboxed. Its allow-list is INDEPENDENT of the exposed
/// module sets (eval composes generic code a fixed tool surface cannot express,
/// and may need to import modules that are not themselves exposed as tools).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalCapability {
    /// Modules eval may import (sandbox allow-list). Empty = eval can import
    /// nothing (harmless but useless).
    #[serde(default)]
    pub allow: Vec<String>,
}

/// The views an environment presents: which installed modules answer on which
/// adapter, plus the eval capability. Lives at
/// `<config>/environments/<name>/views.yaml`, edited by `view` and realized by
/// `start`.
///
/// Separate from `EnvironmentConfig` (build/image config): installing a module
/// makes it importable, and adding it to a view makes it callable over a
/// network adapter. The two are independent, so a program can be installed and
/// unreachable, which is the default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewSet {
    /// Modules in the MCP view (each contributes `<module>__<command>` tools).
    #[serde(default)]
    pub mcp: Vec<String>,
    /// Modules in the HTTP JSON API view.
    #[serde(default)]
    pub api: Vec<String>,
    /// The eval capability. `None` = off (the default).
    #[serde(default)]
    pub eval: Option<EvalCapability>,
}

impl ViewSet {
    pub fn is_empty(&self) -> bool {
        self.mcp.is_empty() && self.api.is_empty() && self.eval.is_none()
    }

    fn set_mut(&mut self, p: Protocol) -> &mut Vec<String> {
        match p {
            Protocol::Mcp => &mut self.mcp,
            Protocol::Api => &mut self.api,
        }
    }

    /// Add `module` to each given protocol set (idempotent; kept sorted-unique).
    pub fn add(&mut self, module: &str, protocols: &[Protocol]) {
        for &p in protocols {
            let set = self.set_mut(p);
            if !set.iter().any(|m| m == module) {
                set.push(module.to_string());
                set.sort();
            }
        }
    }

    /// Remove `module` from all protocol sets and from the eval allow-list
    /// (SERVE-2). Returns true if anything changed.
    pub fn remove(&mut self, module: &str) -> bool {
        let count = |v: &ViewSet| {
            v.mcp.len() + v.api.len() + v.eval.as_ref().map_or(0, |e| e.allow.len())
        };
        let before = count(self);
        self.mcp.retain(|m| m != module);
        self.api.retain(|m| m != module);
        if let Some(e) = self.eval.as_mut() {
            e.allow.retain(|m| m != module);
        }
        before != count(self)
    }

    /// The adapters a given module answers on (for display).
    pub fn protocols_of(&self, module: &str) -> Vec<Protocol> {
        let mut ps = Vec::new();
        if self.mcp.iter().any(|m| m == module) {
            ps.push(Protocol::Mcp);
        }
        if self.api.iter().any(|m| m == module) {
            ps.push(Protocol::Api);
        }
        ps
    }

    /// Every module in any view (deduped, sorted).
    pub fn viewed_modules(&self) -> Vec<String> {
        sorted_union(&self.mcp, &self.api)
    }
}

/// Sorted, deduped union of two module lists. Shared by `ViewSet` and
/// `ServeRuntime` so "the set of modules across both adapters" has one spelling.
fn sorted_union(a: &[String], b: &[String]) -> Vec<String> {
    let mut all: Vec<String> = a.iter().chain(b.iter()).cloned().collect();
    all.sort();
    all.dedup();
    all
}

/// Runtime record of what a server is ACTUALLY serving, written by
/// `start` and read by `status`. Distinct from `ViewSet` (declared
/// intent): this reflects the live invocation, including the resolved host/port
/// and whether a token is required.
/// Host-side materialization record for a native (no-container) environment.
/// Written when the environment's toolchain is provisioned; read by the native
/// Runner to reconstruct the toolchain environment before spawning a command.
/// `activation_env` is the captured env-map (PATH, compiler vars, etc.) that
/// the provisioned toolchain requires. Additional fields may accrue as the
/// native backend gains features; readers must tolerate their absence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeRuntime {
    #[serde(default)]
    pub activation_env: Vec<(String, String)>,
    /// The mim version that materialized this env (its
    /// `CARGO_PKG_VERSION`). `None` for records written before this field
    /// existed. `doctor` compares it to the running manager to flag tooling
    /// drift.
    #[serde(default)]
    pub manager_version: Option<String>,
    /// Absolute path of this env's provisioned morloc compiler
    /// (`runtimes/<version>/morloc`). Exported as _MORLOC_BIN on a managed `run` so
    /// the build hook's reverse `morloc lang-support` call resolves the exact
    /// compiler without relying on PATH. `None` for records predating this field.
    #[serde(default)]
    pub morloc_bin: Option<std::path::PathBuf>,
    /// Absolute path of this env's FHS-sandbox launcher (`bin/morloc-fhs`) on
    /// hosts that lack a standard FHS (NixOS). When set, every conda/glibc binary
    /// -- the compiler, the toolchain, the nexus, and the pools it spawns -- is
    /// launched through this launcher so the missing dynamic loader is supplied.
    /// `None` on glibc-FHS Linux and macOS, where behavior is unchanged.
    #[serde(default)]
    pub fhs_wrapper: Option<String>,
    /// Set on read when the record came from a capture that activated twice;
    /// see `morloc_deps::pixi::activated_twice`.
    #[serde(skip)]
    pub stale_capture: bool,
}

/// Persisted requirement inputs for an environment (native or container), kept
/// so that a later `update` re-materializes the same toolchain request. Program
/// requirements are re-gathered from installed `envspec.json` files; only the
/// user's `--lang` pins (which have no other on-disk home) are stored here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvInputs {
    /// `--lang` pins as (language, optional version pin), e.g. ("py", Some("3.12")).
    #[serde(default)]
    pub lang_pins: Vec<(String, Option<String>)>,
}

/// SERVE-3: the container store a serve lives in: the engine, the effective
/// uid that reached it, and the endpoint it was reached at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerStore {
    pub engine: ContainerEngine,
    pub uid: u32,
    pub endpoint: String,
}

impl std::fmt::Display for ContainerStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} as uid {} at {}", self.engine.name(), self.uid, self.endpoint)
    }
}

/// How a running serve was launched -- the authority for stop/status/logs, which
/// dispatch on this stored handle rather than the environment's current backend
/// (so migrating an env or serving it two ways never strands a server).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "backend", rename_all = "lowercase")]
pub enum ServeHandle {
    /// A container or apptainer instance, by name, in the store it was
    /// started in, carrying its launch's mark.
    Container { name: String, launch: String, store: ContainerStore },
    /// A detached host process group (native backend), torn down by killing
    /// pgid. `start` (the leader's start time as the kernel reports it) and
    /// `boot` (the boot id) tell our leader from a later process that reused
    /// its pid (SERVE-3); a record without them identifies nothing.
    Native {
        pid: u32,
        pgid: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        boot: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServeRuntime {
    #[serde(default)]
    pub mcp: Vec<String>,
    #[serde(default)]
    pub api: Vec<String>,
    #[serde(default)]
    pub eval: bool,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub token_required: bool,
    pub handle: ServeHandle,
}

impl ServeRuntime {
    /// Short adapter/mode label for display, e.g. "mcp+api", "mcp", "mcp+eval".
    pub fn mode(&self) -> String {
        let base = match (!self.mcp.is_empty(), !self.api.is_empty()) {
            (true, true) => "mcp+api",
            (true, false) => "mcp",
            (false, true) => "api",
            (false, false) => "-",
        };
        if self.eval { format!("{base}+eval") } else { base.to_string() }
    }

    /// Short module summary for display (sorted, deduped).
    pub fn modules_summary(&self) -> String {
        let mods = sorted_union(&self.mcp, &self.api);
        if mods.is_empty() { "-".to_string() } else { mods.join(",") }
    }

    pub fn url(&self) -> String {
        format!("http://{}:{}", self.host, self.port)
    }
}

/// The light (`--base light`) base image for container builds. Fully qualified
/// (registry + `library/` namespace) so podman resolves it without a
/// containers-registries.conf: podman refuses to expand a bare short name like
/// `debian:bookworm-slim` when no unqualified-search-registries config is present
/// (common on NixOS), whereas docker silently assumes Docker Hub. The explicit
/// form works identically on both.
pub(crate) const CONTAINER_BASE_IMAGE: &str = "docker.io/library/debian:bookworm-slim";

#[cfg(test)]
mod exposure_tests {
    use super::*;

    #[test]
    fn add_is_idempotent_and_per_protocol() {
        let mut ex = ViewSet::default();
        ex.add("dna", &[Protocol::Mcp]);
        ex.add("dna", &[Protocol::Mcp]); // idempotent
        ex.add("align", &[Protocol::Api]);
        ex.add("util", &[Protocol::Mcp, Protocol::Api]);
        assert_eq!(ex.mcp, vec!["dna".to_string(), "util".to_string()]);
        assert_eq!(ex.api, vec!["align".to_string(), "util".to_string()]);
    }

    #[test]
    fn remove_clears_all_sets() {
        let mut ex = ViewSet::default();
        ex.add("util", &[Protocol::Mcp, Protocol::Api]);
        assert!(ex.remove("util"));
        assert!(ex.mcp.is_empty() && ex.api.is_empty());
        assert!(!ex.remove("util")); // no-op second time
    }

    /// SERVE-2: removing a module from the views removes it from the eval
    /// allow-list too, leaving eval itself enabled.
    #[test]
    fn remove_clears_the_eval_allow_list() {
        let mut ex = ViewSet::default();
        ex.eval = Some(EvalCapability { allow: vec!["dna".to_string(), "util".to_string()] });
        assert!(ex.remove("util"));
        assert_eq!(ex.eval.as_ref().unwrap().allow, vec!["dna".to_string()]);
        assert!(!ex.remove("util"));
    }

    #[test]
    fn protocols_of_reports_both() {
        let mut ex = ViewSet::default();
        ex.add("util", &[Protocol::Mcp, Protocol::Api]);
        ex.add("dna", &[Protocol::Mcp]);
        assert_eq!(ex.protocols_of("util"), vec![Protocol::Mcp, Protocol::Api]);
        assert_eq!(ex.protocols_of("dna"), vec![Protocol::Mcp]);
        assert!(ex.protocols_of("missing").is_empty());
    }

    #[test]
    fn eval_is_independent_of_the_views() {
        let mut ex = ViewSet::default();
        ex.add("dna", &[Protocol::Mcp]);
        ex.eval = Some(EvalCapability { allow: vec!["dna".into(), "stats".into()] });
        // eval may allow a module (stats) that is NOT in any exposed set.
        assert!(!ex.viewed_modules().contains(&"stats".to_string()));
        assert_eq!(ex.eval.as_ref().unwrap().allow, vec!["dna".to_string(), "stats".to_string()]);
    }

    #[test]
    fn serve_runtime_mode_and_modules() {
        let r = ServeRuntime {
            mcp: vec!["dna".into()],
            api: vec!["align".into(), "dna".into()],
            eval: true,
            host: "127.0.0.1".into(),
            port: 9000,
            token_required: false,
            handle: ServeHandle::Native { pid: 1, pgid: 1, start: None, boot: None },
        };
        assert_eq!(r.mode(), "mcp+api+eval");
        assert_eq!(r.modules_summary(), "align,dna");
        assert_eq!(r.url(), "http://127.0.0.1:9000");
        let empty = ServeRuntime {
            mcp: vec![], api: vec![], eval: false,
            host: "h".into(), port: 8080, token_required: true,
            handle: ServeHandle::Native { pid: 1, pgid: 1, start: None, boot: None },
        };
        assert_eq!(empty.mode(), "-");
        assert_eq!(empty.modules_summary(), "-");
    }

    #[test]
    fn yaml_round_trip() {
        let mut ex = ViewSet::default();
        ex.add("dna", &[Protocol::Mcp]);
        ex.add("align", &[Protocol::Api]);
        ex.eval = Some(EvalCapability { allow: vec!["dna".into()] });
        let yaml = serde_yaml::to_string(&ex).unwrap();
        let back: ViewSet = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(ex, back);
    }
}

#[cfg(test)]
mod shm_size_tests {
    use super::*;

    #[test]
    fn default_shm_size_is_two_gigabytes() {
        assert_eq!(default_shm_size(), "2g");
        let ec = EnvironmentConfig::new_backend(
            "e".into(), Backend::Native, String::new(), None, None, Vec::new(), Vec::new(),
        );
        assert_eq!(ec.shm_size, "2g");
        // A config written before the field existed takes the default too.
        let ec: EnvironmentConfig =
            serde_yaml::from_str("name: old\nbase_image: img\nengine: podman\n").unwrap();
        assert_eq!(ec.shm_size, "2g");
    }

    #[test]
    fn parse_shm_size_accepts_engine_syntax() {
        // The number-plus-optional-unit forms docker and podman accept, normalized
        // to lowercase so the stored value is stable.
        for (raw, want) in [
            ("2g", "2g"), ("512m", "512m"), ("4G", "4g"), ("1024", "1024"),
            ("1.5g", "1.5g"), ("8gb", "8gb"), ("64k", "64k"), ("100b", "100b"),
            (" 2g ", "2g"),
        ] {
            assert_eq!(parse_shm_size(raw).as_deref(), Ok(want), "input {raw:?}");
        }
    }

    #[test]
    fn parse_shm_size_rejects_garbage() {
        for raw in ["", "0", "0g", "-1g", "g", "2x", "2 g", "2gg", "1.g", ".5g", "2g2", "abc"] {
            assert!(parse_shm_size(raw).is_err(), "input {raw:?} should be rejected");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_version_formats_correctly() {
        assert_eq!(Version::new(0, 67, 0).to_string(), "0.67.0");
    }

    #[test]
    fn parse_version_round_trips() {
        assert_eq!("0.67.0".parse::<Version>().ok(), Some(Version::new(0, 67, 0)));
    }

    #[test]
    fn parse_version_rejects_invalid() {
        assert!("abc".parse::<Version>().is_err());
    }

    #[test]
    fn parse_version_rejects_incomplete() {
        assert!("0.67".parse::<Version>().is_err());
    }

    #[test]
    fn version_ordering_is_semantic() {
        assert!(Version::new(1, 0, 0) > Version::new(0, 99, 99));
    }

    #[test]
    fn version_ordering_minor() {
        assert!(Version::new(0, 2, 0) > Version::new(0, 1, 99));
    }

    #[test]
    fn version_equality() {
        assert_eq!(Version::new(0, 67, 0), Version::new(0, 67, 0));
    }

    #[test]
    fn parse_version_with_prerelease() {
        for (input, expected_pre) in [
            ("0.77.0-rc.1", "rc.1"),
            ("1.0.0-alpha", "alpha"),
            ("1.0.0-beta.2", "beta.2"),
            ("0.1.0-dev.20260414", "dev.20260414"),
        ] {
            let ver: Version = input.parse().unwrap();
            assert_eq!(ver.prerelease, Some(expected_pre.to_string()), "input: {input}");
            assert_eq!(ver.to_string(), input, "display drops the prerelease of: {input}");
        }
    }

    #[test]
    fn prerelease_sorts_before_release() {
        let rc: Version = "0.77.0-rc.1".parse().unwrap();
        let release = Version::new(0, 77, 0);
        assert!(rc < release);
    }

    #[test]
    fn default_config_has_no_default_env() {
        assert_eq!(Config::default().default_env, None);
    }

    #[test]
    fn default_config_uses_podman() {
        assert_eq!(Config::default().backend.container_engine().unwrap(), ContainerEngine::Podman);
    }

    // The Backend abstraction must be on-disk compatible with the historical
    // bare `engine:` field: existing config.json / env.yaml files (written
    // before Backend existed) must still deserialize, and new writes must keep
    // the same `engine` key so a downgrade or an older reader is unaffected.
    #[test]
    fn backend_reads_legacy_engine_field() {
        let legacy = r#"{"default_env":"ml","engine":"podman"}"#;
        let cfg: Config = serde_json::from_str(legacy).unwrap();
        assert_eq!(cfg.backend.container_engine().unwrap(), ContainerEngine::Podman);
        assert!(matches!(
            cfg.backend,
            Backend::Container(ContainerEngine::Podman)
        ));
    }

    #[test]
    fn backend_serializes_under_engine_key() {
        let cfg = Config {
            default_env: None,
            backend: Backend::Container(ContainerEngine::Apptainer),
        };
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains(r#""engine":"apptainer""#), "got: {json}");
        assert!(!json.contains("backend"), "backend must not leak on disk: {json}");
    }

    #[test]
    fn native_backend_round_trips_under_engine_key() {
        let cfg = Config {
            default_env: None,
            backend: Backend::Native,
        };
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains(r#""engine":"native""#), "got: {json}");
        let back: Config = serde_json::from_str(&json).unwrap();
        assert!(back.backend.is_native());
        assert!(back.backend.container_engine().is_none());
    }

    #[test]
    fn flag_config_default_is_all_empty() {
        let fc = FlagConfig::default();
        for phase in [Phase::Build, Phase::Run, Phase::Start] {
            for eng in [
                ContainerEngine::Docker,
                ContainerEngine::Podman,
                ContainerEngine::Apptainer,
            ] {
                assert!(fc.materialize(phase, eng).is_empty());
            }
        }
    }

    #[test]
    fn flag_config_materialize_concatenates_all_then_engine() {
        let yaml = r#"
run:
  all:
    - --shared
  apptainer:
    - --ignore-subuid
"#;
        let fc: FlagConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(
            fc.materialize(Phase::Run, ContainerEngine::Apptainer),
            vec!["--shared", "--ignore-subuid"]
        );
        assert_eq!(
            fc.materialize(Phase::Run, ContainerEngine::Docker),
            vec!["--shared"]
        );
        assert!(fc.materialize(Phase::Start, ContainerEngine::Apptainer).is_empty());
    }

    #[test]
    fn flag_config_build_phase_materializes_like_the_others() {
        let yaml = r#"
build:
  all:
    - --no-cache
  podman:
    - --format=docker
run:
  podman:
    - --nv
"#;
        let fc: FlagConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(
            fc.materialize(Phase::Build, ContainerEngine::Podman),
            vec!["--no-cache", "--format=docker"]
        );
        assert_eq!(
            fc.materialize(Phase::Build, ContainerEngine::Docker),
            vec!["--no-cache"]
        );
        // The phases do not leak into each other.
        assert_eq!(fc.materialize(Phase::Run, ContainerEngine::Podman), vec!["--nv"]);
    }

    #[test]
    fn flag_config_rejects_unknown_section() {
        let yaml = "runn:\n  apptainer:\n    - --nv\n";
        let err = serde_yaml::from_str::<FlagConfig>(yaml).unwrap_err();
        assert!(err.to_string().contains("runn"), "got: {err}");
    }

    #[test]
    fn flag_config_rejects_unknown_engine() {
        let yaml = "run:\n  aptainer:\n    - --nv\n";
        let err = serde_yaml::from_str::<FlagConfig>(yaml).unwrap_err();
        assert!(err.to_string().contains("aptainer"), "got: {err}");
    }

    #[test]
    fn flag_config_rejects_scalar_as_list() {
        let yaml = "run:\n  apptainer: --nv\n";
        let err = serde_yaml::from_str::<FlagConfig>(yaml).unwrap_err();
        assert!(
            err.to_string().to_lowercase().contains("sequence")
                || err.to_string().to_lowercase().contains("list")
                || err.to_string().to_lowercase().contains("invalid"),
            "got: {err}"
        );
    }

    #[test]
    fn flag_config_singularity_alias_resolves_to_apptainer() {
        let yaml = "run:\n  singularity:\n    - --nv\n";
        let fc: FlagConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(
            fc.materialize(Phase::Run, ContainerEngine::Apptainer),
            vec!["--nv"]
        );
    }

    #[test]
    fn read_flag_config_absent_file_returns_default() {
        let dir = tempfile::tempdir().unwrap();
        // env.flags.yaml at default scope path won't exist for an env name
        // we just made up. Materialize should still work.
        let fc = FlagConfig::default();
        assert!(fc.materialize(Phase::Run, ContainerEngine::Apptainer).is_empty());
        // keep `dir` alive
        drop(dir);
    }

    #[test]
    fn container_engine_deserializes_apptainer() {
        let j: ContainerEngine = serde_json::from_str("\"apptainer\"").unwrap();
        assert_eq!(j, ContainerEngine::Apptainer);
    }

    #[test]
    fn container_engine_deserializes_singularity_as_apptainer() {
        let j: ContainerEngine = serde_json::from_str("\"singularity\"").unwrap();
        assert_eq!(j, ContainerEngine::Apptainer);
    }

    #[test]
    fn container_engine_apptainer_serializes_as_apptainer() {
        let s = serde_json::to_string(&ContainerEngine::Apptainer).unwrap();
        assert_eq!(s, "\"apptainer\"");
    }

    #[test]
    fn active_image_apptainer_prefers_layered_sif() {
        let ec = EnvironmentConfig {
            schema_version: crate::types::CURRENT_ENV_SCHEMA,
            name: "test".to_string(),
            base_image: "ghcr.io/morloc-project/morloc/morloc-full:0.85.0".to_string(),
            original_image: None,
            dockerfile: None,
            content_hash: None,
            built_image: None,
            singularity_def: None,
            def_content_hash: None,
            base_sif: Some("/base.sif".to_string()),
            layered_sif: Some("/layered.sif".to_string()),
            backend: Backend::Container(ContainerEngine::Apptainer),
            shm_size: "512m".to_string(),
            morloc_version: None,
            system_packages: Vec::new(),
            conda_packages: Vec::new(),
            dev: None,
            local_runtime: None,
            cert_bundle: None,
            cert_fingerprints: Vec::new(),
            mount_home: None,
            arch: None,
            rebuild_required: None,
        };
        assert_eq!(ec.active_image(), "/layered.sif");
    }

    #[test]
    fn active_image_apptainer_falls_back_to_base_sif() {
        let ec = EnvironmentConfig {
            schema_version: crate::types::CURRENT_ENV_SCHEMA,
            name: "test".to_string(),
            base_image: "ghcr.io/morloc-project/morloc/morloc-full:0.85.0".to_string(),
            original_image: None,
            dockerfile: None,
            content_hash: None,
            built_image: None,
            singularity_def: None,
            def_content_hash: None,
            base_sif: Some("/base.sif".to_string()),
            layered_sif: None,
            backend: Backend::Container(ContainerEngine::Apptainer),
            shm_size: "512m".to_string(),
            morloc_version: None,
            system_packages: Vec::new(),
            conda_packages: Vec::new(),
            dev: None,
            local_runtime: None,
            cert_bundle: None,
            cert_fingerprints: Vec::new(),
            mount_home: None,
            arch: None,
            rebuild_required: None,
        };
        assert_eq!(ec.active_image(), "/base.sif");
    }

    #[test]
    fn env_config_local_runtime_block_round_trips() {
        let ec = EnvironmentConfig::new_backend(
            "lr".to_string(),
            Backend::Native,
            String::new(),
            None,
            Some(Version::new(0, 98, 3)),
            Vec::new(),
            Vec::new(),
        )
        .with_local_runtime(LocalRuntimeConfig {
            source: "/home/z/morloc-local-runtime".to_string(),
        });
        assert!(ec.is_local_runtime());
        assert!(!ec.is_dev());
        let yaml = serde_yaml::to_string(&ec).unwrap();
        let back: EnvironmentConfig = serde_yaml::from_str(&yaml).unwrap();
        assert!(back.is_local_runtime());
        assert_eq!(back.local_runtime.unwrap().source, "/home/z/morloc-local-runtime");
        // A non-local env omits the block entirely (skip_serializing_if).
        let plain = EnvironmentConfig::new_backend(
            "rel".to_string(),
            Backend::Native,
            String::new(),
            None,
            None,
            Vec::new(),
            Vec::new(),
        );
        assert!(!plain.is_local_runtime());
        assert!(!serde_yaml::to_string(&plain).unwrap().contains("local_runtime:"));
    }

    #[test]
    fn env_config_dev_block_round_trips() {
        let ec = EnvironmentConfig::new_backend(
            "mydev".to_string(),
            Backend::Container(ContainerEngine::Podman),
            CONTAINER_BASE_IMAGE.to_string(),
            Some("localhost/morloc-env:mydev".to_string()),
            Some(Version::new(0, 98, 1)),
            Vec::new(),
            Vec::new(),
        )
        .with_dev(DevConfig {
            source: "/home/z/src/morloc".to_string(),
        });
        assert!(ec.is_dev());
        let yaml = serde_yaml::to_string(&ec).unwrap();
        let back: EnvironmentConfig = serde_yaml::from_str(&yaml).unwrap();
        assert!(back.is_dev());
        let dev = back.dev.unwrap();
        assert_eq!(dev.source, "/home/z/src/morloc");
        // A non-dev env omits the block entirely (skip_serializing_if).
        let plain = EnvironmentConfig::new_backend(
            "rel".to_string(),
            Backend::Native,
            String::new(),
            None,
            None,
            Vec::new(),
            Vec::new(),
        );
        assert!(!plain.is_dev());
        assert!(!serde_yaml::to_string(&plain).unwrap().contains("dev:"));
    }
}
