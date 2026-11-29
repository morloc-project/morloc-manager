//! Native serve leaders: which process a record names, whether it is still
//! that process, and stopping its group.

use crate::container;
use crate::error::{ManagerError, Result};
use crate::types::*;

/// The leader of a recorded native serve, as the system sees it now.
#[derive(Debug, PartialEq, Eq)]
enum ServeLeader {
    /// No process has this pid.
    Gone,
    /// The record was written in an earlier boot.
    OtherBoot,
    /// The pid now names a different process.
    Foreign,
    /// Our leader; a zombie has exited but not been reaped.
    Ours { zombie: bool },
    /// The leader's identity cannot be read or the record lacks it.
    Unknown(String),
}

/// A process's state and start time as the kernel reports them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProcStat {
    zombie: bool,
    start: u64,
}

/// What the system says now about a recorded leader pid.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LeaderNow {
    alive: bool,
    stat: Option<ProcStat>,
    boot: Option<String>,
}

/// The state letter and start time in clock ticks (fields 3 and 22) of
/// `/proc/<pid>/stat`.
#[cfg(target_os = "linux")]
fn proc_stat(pid: u32) -> Option<ProcStat> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name (field 2) may hold spaces and parens; fields resume
    // after its closing paren.
    let rest = &stat[stat.rfind(')')? + 1..];
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let start = fields.nth(18)?.parse().ok()?;
    Some(ProcStat { zombie: state == 'Z', start })
}

/// The state and start time (microseconds since the epoch) of `pid`, from
/// `sysctl(KERN_PROC_PID)`, which answers for any user's process. libc has no
/// `kinfo_proc` for Darwin: its `kp_proc` begins with `p_un`, whose
/// `p_starttime` is a 64-bit `timeval`, and `p_stat` is the byte at offset 36.
#[cfg(target_os = "macos")]
fn proc_stat(pid: u32) -> Option<ProcStat> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid as libc::c_int];
    let mut len: libc::size_t = 0;
    let sysctl = |buf: *mut libc::c_void, len: &mut libc::size_t, mib: &mut [libc::c_int; 4]| unsafe {
        libc::sysctl(mib.as_mut_ptr(), 4, buf, len, std::ptr::null_mut(), 0)
    };
    if sysctl(std::ptr::null_mut(), &mut len, &mut mib) != 0 || len < 40 {
        return None;
    }
    let mut buf = vec![0u8; len];
    if sysctl(buf.as_mut_ptr().cast(), &mut len, &mut mib) != 0 || len < 40 {
        return None;
    }
    let sec = i64::from_ne_bytes(buf[0..8].try_into().ok()?);
    let usec = i32::from_ne_bytes(buf[8..12].try_into().ok()?);
    if sec <= 0 || usec < 0 {
        return None;
    }
    Some(ProcStat {
        zombie: u32::from(buf[36]) == libc::SZOMB,
        start: sec as u64 * 1_000_000 + usec as u64,
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn proc_stat(_pid: u32) -> Option<ProcStat> {
    None
}

/// An id unique to this boot of the machine.
#[cfg(target_os = "linux")]
fn boot_id() -> Option<String> {
    let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    Some(id.trim().to_string()).filter(|s| !s.is_empty())
}

#[cfg(target_os = "macos")]
fn boot_id() -> Option<String> {
    let name = std::ffi::CStr::from_bytes_with_nul(b"kern.bootsessionuuid\0").ok()?;
    let mut buf = [0u8; 128];
    let mut len: libc::size_t = buf.len();
    let rc = unsafe {
        libc::sysctlbyname(name.as_ptr(), buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0)
    };
    if rc != 0 {
        return None;
    }
    let id = String::from_utf8_lossy(&buf[..len.min(buf.len())]);
    Some(id.trim_end_matches('\0').trim().to_string()).filter(|s| !s.is_empty())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn boot_id() -> Option<String> {
    None
}

/// The leader's start time, recorded in a native serve handle at launch.
fn process_start(pid: u32) -> Option<u64> {
    proc_stat(pid).map(|s| s.start)
}

/// The handle of a native serve whose group leader is `pid`.
pub(crate) fn native_serve_handle(pid: u32) -> ServeHandle {
    ServeHandle::Native { pid, pgid: pid, start: process_start(pid), boot: boot_id() }
}

fn leader_now(pid: u32) -> LeaderNow {
    use nix::sys::signal::kill;
    use nix::unistd::Pid;
    let alive = pid > 1 && signal_probe_alive(kill(Pid::from_raw(pid as i32), None));
    LeaderNow { alive, stat: proc_stat(pid), boot: boot_id() }
}

/// SERVE-3: classify a recorded leader by its start time and boot id.
fn classify_leader(start: Option<u64>, boot: Option<&str>, now: &LeaderNow) -> ServeLeader {
    if !now.alive {
        return ServeLeader::Gone;
    }
    if let (Some(recorded), Some(current)) = (boot, now.boot.as_deref()) {
        if recorded != current {
            return ServeLeader::OtherBoot;
        }
    }
    let (Some(start), Some(_)) = (start, boot) else {
        return ServeLeader::Unknown(
            "its serve record, written by an older mim, holds no start time or boot id".to_string(),
        );
    };
    let (Some(stat), Some(_)) = (now.stat, now.boot.as_deref()) else {
        return ServeLeader::Unknown("this system does not report its start time and boot id".to_string());
    };
    if stat.start == start {
        ServeLeader::Ours { zombie: stat.zombie }
    } else {
        ServeLeader::Foreign
    }
}

fn serve_leader(pid: u32, start: Option<u64>, boot: Option<&str>) -> ServeLeader {
    classify_leader(start, boot, &leader_now(pid))
}

/// Whether a native serve is still running: its leader is ours and not a zombie.
pub(crate) fn native_serve_probe(pid: u32, pgid: u32, start: Option<u64>, boot: Option<&str>) -> container::Probe {
    match serve_leader(pid, start, boot) {
        ServeLeader::Ours { zombie: false } => container::Probe::Present,
        ServeLeader::Unknown(why) => container::Probe::Unknown(unknown_leader_message(pid, pgid, &why)),
        _ => container::Probe::Absent,
    }
}

fn unknown_leader_message(pid: u32, pgid: u32, why: &str) -> String {
    format!(
        "mim cannot tell whether pid {pid} (process group {pgid}) is the server it started: {why}. \
         If that process is the server, stop it yourself; then run `mim stop --forget` to drop \
         the record"
    )
}

/// A hint for a serve not found: one started with sudo is root's, recorded in
/// root's trees and, under podman, run in root's container store, none of
/// which this user sees. Empty for root itself.
pub(crate) fn sudo_hint() -> &'static str {
    if nix::unistd::geteuid().is_root() {
        ""
    } else {
        ". A serve started with sudo is visible only to sudo"
    }
}

/// Whether a signal-0 probe found its target. EPERM means the target exists
/// but belongs to another user (a serve started with sudo, say), which is
/// alive, not gone.
fn signal_probe_alive(probe: nix::Result<()>) -> bool {
    matches!(probe, Ok(()) | Err(nix::errno::Errno::EPERM))
}

/// What stopping a recorded native serve did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NativeStop {
    Stopped,
    /// The record was stale; nothing was signalled. The text says why.
    Stale(String),
}

/// SERVE-3: stop the native serve recorded as leader `pid` of group `pgid`.
/// Only a leader proven ours is signalled, through its group; a stale record
/// signals nothing, and an unknown leader is an error.
pub(crate) fn stop_native_serve(pid: u32, pgid: u32, start: Option<u64>, boot: Option<&str>) -> Result<NativeStop> {
    let stale = |why: &str| {
        let mut msg = format!("its server (pid {pid}) {why}");
        let group = nix::unistd::Pid::from_raw(-(pgid as i32));
        if pgid > 1 && signal_probe_alive(nix::sys::signal::kill(group, None)) {
            msg.push_str(&format!(
                "; process group {pgid} is still alive and may hold the old server's pools \
                 (see `ps -g {pgid}`)"
            ));
        }
        Ok(NativeStop::Stale(msg))
    };
    match serve_leader(pid, start, boot) {
        ServeLeader::Ours { .. } => kill_native_group(pgid).map(|()| NativeStop::Stopped),
        ServeLeader::Gone => stale("is gone"),
        ServeLeader::OtherBoot => {
            Ok(NativeStop::Stale(format!("its server (pid {pid}) belonged to an earlier boot")))
        }
        ServeLeader::Foreign => stale("is gone and its pid names another process"),
        ServeLeader::Unknown(why) => Err(ManagerError::EnvError(unknown_leader_message(pid, pgid, &why))),
    }
}

/// SIGTERM then, after a grace period, SIGKILL a native serve process group (the
/// nexus + its pool daemons). Killing the GROUP (negative pid) is what reaps the
/// child pool daemons; SIGTERM first lets the nexus clean its SHM. A group that
/// is already gone is not an error; one this user may not signal is.
fn kill_native_group(pgid: u32) -> Result<()> {
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;
    // -0 is our own group and -1 is every process we may signal.
    if pgid <= 1 {
        return Err(ManagerError::EnvError(format!(
            "refusing to signal process group {pgid} from a serve record"
        )));
    }
    let group = Pid::from_raw(-(pgid as i32));
    term_outcome(pgid, kill(group, Signal::SIGTERM))?;
    for _ in 0..30 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        // Poll the whole GROUP (negative pgid), not just the leader: a pool daemon
        // that ignores SIGTERM and outlives the nexus leader must still gate the
        // early return, or it would be left running (SHM/port leak).
        if !signal_probe_alive(kill(group, None)) {
            return Ok(());
        }
    }
    let _ = kill(group, Signal::SIGKILL);
    Ok(())
}

/// What a SIGTERM to serve group `pgid` means for `stop`.
fn term_outcome(pgid: u32, sent: nix::Result<()>) -> Result<()> {
    match sent {
        Err(nix::errno::Errno::EPERM) => Err(ManagerError::ConfigPermissionDenied(format!(
            "the serve (process group {pgid}) belongs to another user; \
             if it was started with sudo, stop it with `sudo mim stop`"
        ))),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::process::CommandExt;

    #[test]
    fn kill_native_group_reaps_children() {
        use nix::sys::signal::kill;
        use nix::unistd::Pid;
        use std::time::Duration;
        // A leader (setsid session/group leader) that spawns a background child
        // sharing the group -- the shape of the nexus + its pool daemons.
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("child.pid");
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c")
            .arg(format!("sleep 60 & echo $! > {}; wait", pidfile.display()));
        unsafe {
            cmd.pre_exec(|| {
                nix::unistd::setsid()
                    .map(|_| ())
                    .map_err(|e| std::io::Error::from_raw_os_error(e as i32))
            });
        }
        let mut child = cmd.spawn().unwrap();
        let leader = child.id();

        // Wait for the child (grandchild of us) to report its pid.
        let mut grandchild = 0u32;
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(20));
            if let Ok(s) = std::fs::read_to_string(&pidfile) {
                if let Ok(p) = s.trim().parse::<u32>() {
                    grandchild = p;
                    break;
                }
            }
        }
        assert!(grandchild != 0, "child pid was not captured");
        assert!(
            kill(Pid::from_raw(grandchild as i32), None).is_ok(),
            "child should be alive before the group kill"
        );

        kill_native_group(leader).unwrap();
        // In production the nexus is reparented to init and reaped there; in the
        // test WE are the leader's parent, so reap its zombie before asserting.
        let _ = child.wait();

        // The child pool daemon received the group SIGTERM. It is either fully
        // reaped, or (under a subreaper that hasn't reaped it yet) a zombie --
        // both prove the kill reached the WHOLE group, not just the leader. The
        // failure mode we're guarding against is an orphan still sleeping.
        let dead_or_zombie = |pid: u32| -> bool {
            if kill(Pid::from_raw(pid as i32), None).is_err() {
                return true; // gone
            }
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                // State char follows the "(comm)"; 'Z' = zombie (terminated).
                Ok(stat) => stat
                    .rsplit(')')
                    .next()
                    .map(|rest| rest.trim_start().starts_with('Z'))
                    .unwrap_or(false),
                Err(_) => true, // no /proc: the kill(0)==err path above governs
            }
        };
        let mut ok = false;
        for _ in 0..100 {
            if dead_or_zombie(grandchild) {
                ok = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(ok, "child pool daemon must be terminated by the group kill (not left an orphan)");
    }

    /// SERVE-3: identity is the start time and the boot id; anything less is
    /// Unknown, never trusted.
    #[test]
    fn a_serve_leader_is_classified_by_start_time_and_boot() {
        let now = |alive, stat: Option<(bool, u64)>, boot: Option<&str>| LeaderNow {
            alive,
            stat: stat.map(|(zombie, start)| ProcStat { zombie, start }),
            boot: boot.map(str::to_string),
        };
        let live = now(true, Some((false, 7)), Some("b"));
        assert_eq!(classify_leader(Some(7), Some("b"), &live), ServeLeader::Ours { zombie: false });
        assert_eq!(
            classify_leader(Some(7), Some("b"), &now(true, Some((true, 7)), Some("b"))),
            ServeLeader::Ours { zombie: true }
        );
        assert_eq!(classify_leader(Some(8), Some("b"), &live), ServeLeader::Foreign);
        assert_eq!(classify_leader(Some(7), Some("a"), &live), ServeLeader::OtherBoot);
        assert_eq!(classify_leader(Some(7), Some("b"), &now(false, None, Some("b"))), ServeLeader::Gone);
        let unknown = |l| matches!(l, ServeLeader::Unknown(_));
        assert!(unknown(classify_leader(None, Some("b"), &live)));
        assert!(unknown(classify_leader(Some(7), None, &live)));
        assert!(unknown(classify_leader(Some(7), Some("b"), &now(true, None, Some("b")))));
        assert!(unknown(classify_leader(Some(7), Some("b"), &now(true, Some((false, 7)), None))));
    }

    /// The system's view of a real child: its identity matches the one
    /// recorded at spawn, a zombie is still ours, and a reaped one is gone.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_spawned_serve_leader_is_recognised_as_ours() {
        use std::os::unix::process::CommandExt;
        let boot = boot_id().expect("a boot id");
        let mut live = std::process::Command::new("sleep");
        live.arg("60").process_group(0);
        let mut live = live.spawn().unwrap();
        let pid = live.id();
        let start = process_start(pid).expect("a start time");
        assert_eq!(serve_leader(pid, Some(start), Some(&boot)), ServeLeader::Ours { zombie: false });
        assert_eq!(serve_leader(pid, Some(start + 1), Some(&boot)), ServeLeader::Foreign);
        let other = std::process::id();
        assert_eq!(serve_leader(other, Some(start), Some(&boot)), ServeLeader::Foreign);
        let _ = live.kill();
        let _ = live.wait();

        let mut dead = std::process::Command::new("true").spawn().unwrap();
        let zpid = dead.id();
        let zstart = process_start(zpid);
        let mut zombie = false;
        for _ in 0..200 {
            if proc_stat(zpid).is_some_and(|s| s.zombie) {
                zombie = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(zombie, "the exited child never read as a zombie");
        assert_eq!(serve_leader(zpid, zstart, Some(&boot)), ServeLeader::Ours { zombie: true });
        let _ = dead.wait();
        assert_eq!(serve_leader(zpid, zstart, Some(&boot)), ServeLeader::Gone);
    }

    /// SERVE-3: a record whose leader is gone is stale. Its process group,
    /// still alive here, is never signalled: its id alone proves nothing.
    #[test]
    fn stop_never_signals_the_group_of_a_gone_leader() {
        use std::os::unix::process::CommandExt;
        let tmp = tempfile::tempdir().unwrap();
        let pidfile = tmp.path().join("member");
        let mut leader = std::process::Command::new("sh");
        leader
            .args(["-c", "sleep 60 & echo $! > \"$1\"", "sh"])
            .arg(&pidfile)
            .process_group(0);
        let mut leader = leader.spawn().unwrap();
        let pid = leader.id();
        let start = process_start(pid);
        leader.wait().unwrap();
        let member: i32 = fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
        let member = nix::unistd::Pid::from_raw(member);
        stop_native_serve(pid, pid, start, boot_id().as_deref()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        // A signalled orphan may linger as a zombie, which answers kill(0).
        let alive = proc_stat(member.as_raw() as u32).is_some_and(|s| !s.zombie);
        let _ = nix::sys::signal::kill(member, nix::sys::signal::Signal::SIGKILL);
        assert!(alive, "stop signalled the group of a leader that is gone");
    }

    /// A serve owned by another user answers a signal probe with EPERM. It is
    /// alive, and stopping it is an error rather than a reported success.
    #[test]
    fn a_serve_owned_by_another_user_is_alive_and_cannot_be_stopped() {
        use nix::errno::Errno;
        assert!(signal_probe_alive(Ok(())));
        assert!(signal_probe_alive(Err(Errno::EPERM)));
        assert!(!signal_probe_alive(Err(Errno::ESRCH)));
        let err = term_outcome(4242, Err(Errno::EPERM)).unwrap_err().to_string();
        assert!(err.contains("another user") && err.contains("sudo mim stop"), "{err}");
        assert!(term_outcome(4242, Err(Errno::ESRCH)).is_ok());
        assert!(term_outcome(4242, Ok(())).is_ok());
    }

    /// Group 0 is our own and -1 addresses every process we may signal; a
    /// record holding either must never reach kill(2).
    #[test]
    fn a_serve_record_cannot_signal_our_group_or_every_process() {
        assert!(kill_native_group(0).is_err());
        assert!(kill_native_group(1).is_err());
        assert_eq!(serve_leader(0, Some(1), Some("b")), ServeLeader::Gone);
        assert_eq!(serve_leader(1, Some(1), Some("b")), ServeLeader::Gone);
    }
}
