//! SLURM submission bridge for containerized morloc runs.
//!
//! `mim run --slurm-bridge` spawns this server on a Unix
//! domain socket on the host, bind-mounts the socket into the
//! container at `/run/morloc-bridge.sock`, and sets
//! `MORLOC_BRIDGE_SOCKET=/run/morloc-bridge.sock` inside. The
//! container's libmorloc.so (see `morloc-runtime/src/slurm_bridge.rs`
//! for the matching client) talks one JSON object per connection.
//!
//! # Bridge JSON RPC v1 -- canonical spec
//!
//! This is the source of truth for the wire contract; the client crate
//! mirrors it.
//!
//! ## Transport
//!
//! * Unix domain socket, owner-rw (0600).
//! * Path inside the driver container: `/run/morloc-bridge.sock`.
//! * Client locates it via env var `MORLOC_BRIDGE_SOCKET`. Absent or
//!   empty means "no bridge"; libmorloc falls back to the direct
//!   sbatch path.
//! * Connection-per-request: client connects, writes one request,
//!   reads one reply, closes.
//! * All payloads are UTF-8 JSON; the request and the reply are each
//!   terminated by a single `\n`.
//!
//! ## Request envelope
//!
//! Discriminated by the `op` string. Two ops are defined:
//!
//! * `"submit"` - submit a SLURM job, get back the job id.
//! * `"status"` - look up the state of a previously-submitted job.
//!
//! Unknown ops produce an `{"error": "..."}` reply.
//!
//! ## submit
//!
//! Request:
//!
//! ```json
//! {
//!   "op": "submit",
//!   "inner_argv": ["<nexus>", "run", "--call-packet", "<pkt>",
//!                   "--socket-base", "<base>",
//!                   "--output-file", "<res>",
//!                   "--output-form", "packet", "<manifest>"],
//!   "stdout":   "<string>",
//!   "stderr":   "<string>",
//!   "resources": {
//!     "mem_gb": <integer>,
//!     "time_s": <integer>,
//!     "cpus":   <integer>,
//!     "gpus":   <integer>
//!   }
//! }
//! ```
//!
//! Fields:
//!
//! * `inner_argv` - the logical command to run on the compute node,
//!   expressed as an argv list (one shell token per element). The
//!   bridge prepends `["<mim>", "run", "--env", "<name>",
//!   "--slurm-bridge", "--"]` then shell-escapes the whole vector into a single string
//!   for sbatch --wrap. /bin/sh on the compute node parses the
//!   quoted tokens back into argv, mim hands everything
//!   after `--` to the in-container nexus. The runtime never
//!   shell-quotes anything; quoting is a bridge-side concern. The
//!   `--slurm-bridge` flag in the wrap is what enables nested
//!   remote dispatch from compute-node pools.
//! * `stdout`, `stderr` - absolute paths the bridge passes to sbatch
//!   as `-o <stdout> -e <stderr>`.
//! * `resources.mem_gb` - requested memory in GiB, `--mem=<N>G` when
//!   0 or more (SLURM reads 0 as all of a node's memory).
//! * `resources.time_s` - wall time in seconds, `--time=D-HH:MM:SS`
//!   when 0 or more (SLURM reads 0 as no limit).
//! * `resources.cpus` - `--cpus-per-task=<N>` when 1 or more.
//! * `resources.gpus` - `--gres=gpu:<N>` when 1 or more. Many SLURM
//!   installs reject `--gres=gpu:0` when no gpu gres is defined.
//!
//! A resource outside those ranges is unset (the client sends -1): its
//! flag is omitted, so the cluster's default applies.
//!
//! Reply (success):
//!
//! ```json
//! { "job_id": <uint32> }
//! ```
//!
//! The job id comes from `sbatch --parsable` stdout.
//!
//! Reply (failure):
//!
//! ```json
//! { "error": "<string>" }
//! ```
//!
//! The string is intended for direct display to the user via the
//! morloc runtime's error path. Examples: `"sbatch exit 1: Invalid
//! partition"`, `"spawn sbatch: No such file or directory"`.
//!
//! Either `job_id` or `error` is present in a reply; never both,
//! never neither.
//!
//! ## status
//!
//! Request:
//!
//! ```json
//! { "op": "status", "job_id": <uint32> }
//! ```
//!
//! Reply (success):
//!
//! ```json
//! { "state": "<state>" }
//! ```
//!
//! Where `state` is exactly one of these five canonical strings:
//!
//! | state       | semantics                                          |
//! |-------------|----------------------------------------------------|
//! | `PENDING`   | submitted, not yet started                         |
//! | `RUNNING`   | executing on a compute node                        |
//! | `COMPLETED` | exited 0                                           |
//! | `FAILED`    | exited non-zero / TIMEOUT / NODE_FAIL / OOM        |
//! | `CANCELLED` | scancel'd or killed by an admin                    |
//!
//! Other sacct states (e.g. `SUSPENDED`, `REQUEUED`) are normalized
//! to `RUNNING` so the client keeps polling. The runtime treats
//! `COMPLETED`, `FAILED`, and `CANCELLED` identically as "terminal";
//! the result file (or its absence) is the next signal.
//!
//! Reply (failure):
//!
//! ```json
//! { "error": "<string>" }
//! ```
//!
//! Used when `sacct` itself fails (binary not found, exit != 0). The
//! client treats any error reply as "keep polling"; the submit path
//! is the place where bridge problems surface to the user.
//!
//! ## Versioning
//!
//! No schema version field. The client and server ship in the same
//! morloc release; cross-version compatibility is enforced upstream
//! by the manifest's `morloc_version` check.
//!
//! ## End-to-end example
//!
//! ```text
//! C -> {"op":"submit","inner_argv":["/opt/morloc/bin/nexus","run","--call-packet","/h/u/.cache/morloc/cache/_remote/n1-42-0-17/call.dat","--socket-base","py-pipe","--output-file","/h/u/.cache/morloc/cache/_remote/n1-42-0-17/result.dat","--output-form","packet","/h/u/p/manifest.json"],"stdout":"/h/u/.cache/morloc/cache/_remote/n1-42-0-17/job.out","stderr":"/h/u/.cache/morloc/cache/_remote/n1-42-0-17/job.err","resources":{"mem_gb":32,"time_s":3600,"cpus":8,"gpus":0}}
//! S <- {"job_id":12345678}
//! ```
//!
//! The server then runs:
//!
//! ```sh
//! sbatch --parsable \
//!   -o /h/u/.cache/morloc/cache/_remote/n1-42-0-17/job.out \
//!   -e /h/u/.cache/morloc/cache/_remote/n1-42-0-17/job.err \
//!   --mem=32G --time=0-01:00:00 --cpus-per-task=8 \
//!   --wrap="'/home/u/.local/bin/mim' 'run' '--env' 'hpc' '--slurm-bridge' '--' '/opt/morloc/bin/nexus' 'run' '--call-packet' '/h/u/.cache/morloc/cache/_remote/n1-42-0-17/call.dat' '--socket-base' 'py-pipe' '--output-file' '/h/u/.cache/morloc/cache/_remote/n1-42-0-17/result.dat' '--output-form' 'packet' '/h/u/p/manifest.json'"
//! ```
//!
//! Status polling:
//!
//! ```text
//! C -> {"op":"status","job_id":12345678}
//! S <- {"state":"RUNNING"}
//!
//! ...   (client sleeps, polls again)
//!
//! C -> {"op":"status","job_id":12345678}
//! S <- {"state":"COMPLETED"}
//! ```
//!
//! The driver pool's `remote_call` then reads
//! `/h/u/p/.morloc-cache/a8d.dat` directly from the shared FS. The
//! bridge never touches the result data.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use crate::types::EnvironmentConfig;
use crate::types::ContainerEngine;
use crate::error::ManagerError;

/// Static configuration the bridge needs to compose a SLURM wrap.
///
/// The remote container is brought up by `mim run` on the
/// compute node -- not by the bridge directly calling `apptainer exec`.
/// That keeps every nexus invocation (driver or compute-node) symmetric
/// with respect to env lookup, SIF resolution, $HOME mounts, and
/// MORLOC_HOME setup: mim owns all of that, and the bridge
/// just shells out to it. The only required information is the
/// absolute path to the mim binary (which must be reachable
/// at the same path on every compute node, typically via NFS-shared
/// $HOME).
#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub morloc_manager_exe: PathBuf,
    /// Environment the compute-node `mim run` must target. The bridge
    /// pins this explicitly (`run --env <name>`) so every worker uses the same
    /// env as the driver, independent of the host's default-environment tag.
    pub env_name: String,
}

/// Owns the listener thread + socket path. Drop tears the bridge down
/// cleanly so subsequent `mim run` invocations don't trip
/// over stale sockets.
pub struct BridgeHandle {
    sock_path: PathBuf,
    shutdown: Arc<AtomicBool>,
    listener_thread: Option<JoinHandle<()>>,
}

impl BridgeHandle {
    pub fn sock_path(&self) -> &Path {
        &self.sock_path
    }

    fn shutdown_inner(&mut self) {
        if self.shutdown.swap(true, Ordering::SeqCst) {
            return;
        }
        // Nudge the listener loop out of its accept poll by
        // self-connecting; the nonblocking listener will see the
        // shutdown flag on its next iteration.
        let _ = UnixStream::connect(&self.sock_path);
        if let Some(h) = self.listener_thread.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_file(&self.sock_path);
    }
}

impl Drop for BridgeHandle {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

/// Start a bridge listener on `sock_path`. The socket is created with
/// 0600 perms (Unix sockets inherit umask; we tighten explicitly to
/// keep submission private to the calling user). Returns once the
/// listener is bound and ready to accept; the listener runs on a
/// background thread until the returned handle is dropped.
pub fn spawn_bridge(sock_path: &Path, cfg: BridgeConfig) -> Result<BridgeHandle, String> {
    // Best-effort cleanup of a stale socket from a crashed prior run.
    let _ = std::fs::remove_file(sock_path);

    let listener = UnixListener::bind(sock_path)
        .map_err(|e| format!("bind {}: {}", sock_path.display(), e))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("nonblocking: {}", e))?;

    // Restrict the socket to owner-rw so other users on the host
    // can't submit slurm jobs through our bridge.
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o600));

    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_t = shutdown.clone();
    let sock_owned = sock_path.to_path_buf();
    let cfg_owned = cfg;

    let listener_thread = thread::spawn(move || {
        run_listener(listener, shutdown_t, cfg_owned);
    });

    Ok(BridgeHandle {
        sock_path: sock_owned,
        shutdown,
        listener_thread: Some(listener_thread),
    })
}

fn run_listener(listener: UnixListener, shutdown: Arc<AtomicBool>, cfg: BridgeConfig) {
    while !shutdown.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _addr)) => {
                let cfg_h = cfg.clone();
                thread::spawn(move || {
                    handle_conn(stream, &cfg_h);
                });
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                eprintln!("[mim bridge] accept failed: {}", e);
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

// ── Wire protocol ────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    Submit {
        /// The inner command to run on the compute node, expressed as
        /// an argv list (one shell token per element). The bridge
        /// prepends `[<mim>, run, --slurm-bridge, --]` and
        /// shell-escapes once when composing the sbatch --wrap. The
        /// runtime stays out of shell-quoting entirely.
        inner_argv: Vec<String>,
        stdout: String,
        stderr: String,
        resources: ResourceSpec,
    },
    Status {
        job_id: u32,
    },
}

#[derive(Debug, Deserialize)]
struct ResourceSpec {
    mem_gb: i32,
    time_s: i32,
    cpus: i32,
    gpus: i32,
}

#[derive(Serialize)]
struct SubmitReply {
    #[serde(skip_serializing_if = "Option::is_none")]
    job_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct StatusReply {
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn handle_conn(stream: UnixStream, cfg: &BridgeConfig) {
    // Give each request a generous read window; submission can hang
    // briefly on a busy slurm controller.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let reader = BufReader::new(stream.try_clone().expect("clone stream"));
    let mut writer = stream;

    let mut line = String::new();
    let mut lr = reader;
    if let Err(e) = lr.read_line(&mut line) {
        let _ = writeln!(writer, "{}", err_json(&format!("read: {}", e)));
        return;
    }
    if line.trim().is_empty() {
        return;
    }

    let reply = match serde_json::from_str::<Request>(line.trim()) {
        Ok(Request::Submit { inner_argv, stdout, stderr, resources }) => {
            handle_submit(cfg, &inner_argv, &stdout, &stderr, &resources)
        }
        Ok(Request::Status { job_id }) => handle_status(job_id),
        Err(e) => err_json(&format!("decode request '{}': {}", line.trim(), e)),
    };

    let _ = writeln!(writer, "{}", reply);
    let _ = writer.flush();
}

fn err_json(msg: &str) -> String {
    // Manual escape to avoid pulling json_macros for a single field.
    let escaped = msg.replace('\\', "\\\\").replace('"', "\\\"");
    format!("{{\"error\":\"{}\"}}", escaped)
}

// ── Submit ───────────────────────────────────────────────────────────

fn handle_submit(
    cfg: &BridgeConfig,
    inner_argv: &[String],
    stdout: &str,
    stderr: &str,
    res: &ResourceSpec,
) -> String {
    // Wrap the logical nexus invocation in `mim run --env
    // <name> --slurm-bridge -- ...`. Each compute node thereby brings
    // up the same env's container (same .sif, same $HOME mount, same
    // MORLOC_HOME) AS THE DRIVER -- the env is pinned explicitly rather
    // than resolved from the host's default tag, so a login-node
    // default change mid-run cannot repoint in-flight workers. It also
    // spawns its own bridge UDS so the in-container nexus can dispatch
    // nested remote calls back to slurm on the worker host. Without
    // --slurm-bridge the leaf case still works but the in-container
    // nexus has no bridge to talk to and any nested labeled call fails
    // with "MORLOC_BRIDGE_SOCKET unset".
    //
    // The full argv `[mim, run, --env, <name>,
    // --slurm-bridge, --, <inner_argv>...]` is shell-escaped once into
    // a single string for sbatch --wrap. /bin/sh on the compute node
    // parses it back into argv, mim hands everything after
    // `--` to the in-container nexus. One quoting boundary, end to end.
    let mut argv: Vec<String> = Vec::with_capacity(inner_argv.len() + 6);
    argv.push(cfg.morloc_manager_exe.to_string_lossy().into_owned());
    argv.push("run".to_string());
    argv.push("--env".to_string());
    argv.push(cfg.env_name.clone());
    argv.push("--slurm-bridge".to_string());
    argv.push("--".to_string());
    argv.extend(inner_argv.iter().cloned());

    let inner: String = argv
        .iter()
        .map(|a| shell_arg(a))
        .collect::<Vec<_>>()
        .join(" ");

    let wrap_arg = format!("--wrap={}", inner);

    let mut cmd = Command::new("sbatch");
    cmd.arg("--parsable")
        .arg("-o").arg(stdout)
        .arg("-e").arg(stderr)
        .args(resource_args(res))
        .arg(&wrap_arg)
        .stdin(Stdio::null());
    let output = cmd.output();

    let output = match output {
        Ok(o) => o,
        Err(e) => return err_json(&format!("spawn sbatch: {}", e)),
    };

    if !output.status.success() {
        let stderr_msg = String::from_utf8_lossy(&output.stderr);
        return err_json(&format!(
            "sbatch exit {}: {}",
            output.status.code().unwrap_or(-1),
            stderr_msg.trim()
        ));
    }

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let job_id = stdout_str.trim().split(';').next().unwrap_or("").trim();
    match job_id.parse::<u32>() {
        Ok(id) => serde_json::to_string(&SubmitReply {
            job_id: Some(id),
            error: None,
        })
        .unwrap_or_else(|_| err_json("encode reply")),
        Err(_) => err_json(&format!("unrecognized sbatch output: {}", stdout_str.trim())),
    }
}

// ── Status ───────────────────────────────────────────────────────────

fn handle_status(job_id: u32) -> String {
    let output = Command::new("sacct")
        .arg("-j")
        .arg(job_id.to_string())
        .arg("--format=State")
        .arg("--noheader")
        .stdin(Stdio::null())
        .output();

    let output = match output {
        Ok(o) => o,
        Err(e) => return err_json(&format!("spawn sacct: {}", e)),
    };

    if !output.status.success() {
        let stderr_msg = String::from_utf8_lossy(&output.stderr);
        return err_json(&format!(
            "sacct exit {}: {}",
            output.status.code().unwrap_or(-1),
            stderr_msg.trim()
        ));
    }

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    // sacct emits one row per job step; the first non-empty token
    // captures the parent state. Anything sacct doesn't recognize
    // bubbles back to the client as "UNKNOWN" via the matched-state
    // fallthrough.
    let state = stdout_str
        .lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .map(|l| l.split('+').next().unwrap_or(l).trim().to_string())
        .unwrap_or_else(|| "PENDING".to_string());

    let canonical = match state.as_str() {
        s if s.starts_with("PENDING") => "PENDING",
        s if s.starts_with("RUNNING") => "RUNNING",
        s if s.starts_with("COMPLETED") => "COMPLETED",
        s if s.starts_with("FAILED") => "FAILED",
        s if s.starts_with("CANCELLED") => "CANCELLED",
        s if s.starts_with("TIMEOUT") => "FAILED",
        s if s.starts_with("NODE_FAIL") => "FAILED",
        s if s.starts_with("OUT_OF_MEMORY") => "FAILED",
        _ => "RUNNING",
    };

    serde_json::to_string(&StatusReply {
        state: Some(canonical.into()),
        error: None,
    })
    .unwrap_or_else(|_| err_json("encode reply"))
}

// ── Helpers ──────────────────────────────────────────────────────────

/// Wrap a string as a single shell-quoted token. The protocol carries
/// arbitrary user paths (cache filenames, SIF locations) so we never
/// trust the input to be space- or quote-free.
fn shell_arg(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// SLURM's `D-HH:MM:SS` for a walltime in seconds.
fn format_slurm_time(seconds: i32) -> String {
    let (d, rem) = (seconds / 86400, seconds % 86400);
    format!("{}-{:02}:{:02}:{:02}", d, rem / 3600, rem % 3600 / 60, rem % 60)
}

/// The sbatch flags for a job's resources, omitting every unset one. The
/// morloc runtime's `sbatch_resource_args` builds the same flags for a
/// direct submission.
fn resource_args(res: &ResourceSpec) -> Vec<String> {
    let mut args = Vec::new();
    if res.mem_gb >= 0 { args.push(format!("--mem={}G", res.mem_gb)); }
    if res.time_s >= 0 { args.push(format!("--time={}", format_slurm_time(res.time_s))); }
    if res.cpus > 0 { args.push(format!("--cpus-per-task={}", res.cpus)); }
    if res.gpus > 0 { args.push(format!("--gres=gpu:{}", res.gpus)); }
    args
}

/// Fixed in-container path the SLURM bridge socket is bind-mounted to.
/// libmorloc.so reads this via `MORLOC_BRIDGE_SOCKET` (set when
/// `mim run --slurm-bridge` is in effect).
pub(crate) const BRIDGE_SOCK_IN_CONTAINER: &str = "/run/morloc-bridge.sock";

/// Pick a per-process socket path under `$XDG_RUNTIME_DIR` (or `/tmp`
/// fallback). The pid suffix avoids collisions across concurrent
/// `mim run --slurm-bridge` invocations.
fn bridge_socket_path() -> std::path::PathBuf {
    let dir = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/tmp".to_string());
    std::path::PathBuf::from(dir).join(format!("morloc-bridge-{}.sock", std::process::id()))
}

/// Validate the given env can host a SLURM bridge and spawn one. The
/// returned handle owns the listener thread + socket; dropping it
/// shuts the bridge down and unlinks the socket.
///
/// The bridge does NOT directly invoke `apptainer exec` on the compute
/// node; the wrap command is `mim run --env <name>
/// --slurm-bridge -- <nexus> --call-packet ...` so each compute-node
/// nexus comes up under the same env the driver uses (and can
/// recursively dispatch further remote calls). The bridge carries the
/// absolute path to the mim binary (the currently-running
/// process) and the env name to pin on every worker.
pub(crate) fn setup_slurm_bridge(ec: &EnvironmentConfig) -> crate::error::Result<BridgeHandle> {
    // Apptainer is the recommended engine for HPC -- its `.sif` is a
    // single shared-FS file and `$HOME` auto-mount makes path mirroring
    // automatic. Other engines work as long as the user can get the
    // image onto every compute node (registry pull or pre-populated
    // store); warn but don't reject so users on Podman/Docker clusters
    // aren't forced to recreate envs.
    if ec.engine()? != ContainerEngine::Apptainer {
        eprintln!(
            "warning: SLURM bridge with engine {:?}: ensure the env's image is \
             reachable from every compute node (registry or pre-populated \
             store). Apptainer is the recommended engine on HPC clusters.",
            ec.engine()?,
        );
    }

    // Sanity: confirm the env was actually built so the compute-node
    // `mim run` won't fail at image lookup. Equivalent to
    // `active_image()` resolving to a real path/tag.
    let image = ec.active_image();
    if image.is_empty() {
        return Err(ManagerError::EnvError(
            "Environment has no resolvable image. Run `mim update` first.".into(),
        ));
    }

    // The wrap command on the compute node is
    //   <this mim> run --slurm-bridge -- <nexus> --call-packet ...
    // For path-mirroring to work, this binary must be at the same
    // absolute path on every compute node. The typical setup is
    // `~/.local/bin/mim` on NFS-mounted $HOME; users with a
    // non-mirrored layout need to install mim at a path
    // visible to every node.
    let morloc_manager_exe = std::env::current_exe().map_err(|e| {
        ManagerError::EnvError(format!("resolve mim path: {e}"))
    })?;

    let sock_path = bridge_socket_path();
    spawn_bridge(
        &sock_path,
        BridgeConfig { morloc_manager_exe, env_name: ec.name.clone() },
    )
    .map_err(|e| ManagerError::EnvError(format!("spawn slurm bridge: {e}")))
}

#[cfg(test)]
mod resource_tests {
    use super::*;

    #[test]
    fn an_unset_resource_is_left_to_the_cluster_default() {
        let none = ResourceSpec { mem_gb: -1, time_s: -1, cpus: -1, gpus: 0 };
        assert!(resource_args(&none).is_empty());
        let zero = ResourceSpec { mem_gb: 0, time_s: 0, cpus: 0, gpus: 0 };
        assert_eq!(resource_args(&zero), ["--mem=0G", "--time=0-00:00:00"]);
        let all = ResourceSpec { mem_gb: 32, time_s: 90061, cpus: 8, gpus: 2 };
        assert_eq!(resource_args(&all), ["--mem=32G", "--time=1-01:01:01", "--cpus-per-task=8", "--gres=gpu:2"]);
    }
}
