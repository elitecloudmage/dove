use std::{
    ffi::OsString,
    io,
    os::unix::process::{CommandExt as _, ExitStatusExt as _},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Mutex, Once, PoisonError},
};

use super::{Census, Process, Spawned};

#[cfg(target_os = "linux")]
use super::linux as os;
#[cfg(target_os = "macos")]
use super::macos as os;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use other as os;

/// A command's process group.
pub(super) struct Tree {
    pgid: libc::pid_t,
    /// What the OS keeps to list the group again cheaply.
    group: os::Group,
}

impl Tree {
    pub(super) fn prepare(command: &mut Command) {
        command.process_group(0);
    }

    pub(super) fn adopt(child: &Child) -> io::Result<Self> {
        Self::adopt_pid(child.id())
    }

    /// `pid` must lead its own process group.
    pub(super) fn adopt_pid(pid: u32) -> io::Result<Self> {
        let pgid = libc::pid_t::try_from(pid).map_err(io::Error::other)?;
        Ok(Tree { pgid, group: os::group() })
    }

    pub(super) fn kill(&self) {
        // SAFETY: signalling a process group this tree owns.
        unsafe {
            libc::kill(-self.pgid, libc::SIGKILL);
        }
    }

    pub(super) fn live_count(&self) -> Option<usize> {
        if let Some(count) = os::count_group(self.pgid) {
            return Some(count);
        }
        // SAFETY: signal 0 only checks that the group exists.
        let alive = unsafe { libc::kill(-self.pgid, 0) } == 0;
        if alive { None } else { Some(0) }
    }

    pub(super) fn census(&self) -> Option<Census> {
        os::census(self.pgid, &self.group)
    }

    /// Not counted here (that note is for Windows, where starting a program
    /// is slow).
    pub(super) fn spawned(&self) -> Option<Spawned> {
        None
    }

    pub(super) fn kill_at_exit(&self) {
        static HOOK: Once = Once::new();
        // SAFETY: `kill_all` is a plain `extern "C" fn()` that never unwinds.
        HOOK.call_once(|| unsafe {
            libc::atexit(kill_all);
        });
        let mut groups = AT_EXIT.lock().unwrap_or_else(PoisonError::into_inner);
        if !groups.contains(&self.pgid) {
            groups.push(self.pgid);
        }
    }

    pub(super) fn release(&mut self) {
        AT_EXIT.lock().unwrap_or_else(PoisonError::into_inner).retain(|&pgid| pgid != self.pgid);
    }
}

/// The groups [`Tree::kill_at_exit`] kills when dove exits.
static AT_EXIT: Mutex<Vec<libc::pid_t>> = Mutex::new(Vec::new());

extern "C" fn kill_all() {
    // A thread holding the list at exit: leave it (never block exit).
    let Ok(groups) = AT_EXIT.try_lock() else { return };
    for &pgid in groups.iter() {
        // SAFETY: signalling a process group a live tree owns.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

fn pid_t(pid: u32) -> Option<libc::pid_t> {
    libc::pid_t::try_from(pid).ok().filter(|&pid| pid > 0)
}

/// How long [`kill_tree`] gives a process to end on SIGTERM before SIGKILL.
const TERM_GRACE: std::time::Duration = std::time::Duration::from_secs(3);
/// How often [`kill_tree`] looks whether it ended in that time.
const TERM_POLL: std::time::Duration = std::time::Duration::from_millis(50);

pub(super) fn kill_tree(pid: u32) {
    let Some(pid) = pid_t(pid) else { return };
    // SAFETY: plain signals.
    let target = unsafe {
        if libc::kill(-pid, libc::SIGTERM) == 0 {
            -pid
        } else if libc::kill(pid, libc::SIGTERM) == 0 {
            // It leads no group: it alone.
            pid
        } else {
            return;
        }
    };
    // One that ignores SIGTERM (or hangs handling it) gets SIGKILL after
    // the grace, on a thread of its own so the caller can reap it meanwhile.
    let _ = std::thread::Builder::new().name("dove-kill-tree".into()).spawn(move || {
        let deadline = std::time::Instant::now() + TERM_GRACE;
        while std::time::Instant::now() < deadline {
            std::thread::sleep(TERM_POLL);
            // SAFETY: signal 0 only checks that the process (group) exists.
            if unsafe { libc::kill(target, 0) } != 0 {
                return;
            }
        }
        // SAFETY: a plain signal to what SIGTERM was sent to.
        unsafe {
            libc::kill(target, libc::SIGKILL);
        }
    });
}

pub(super) fn alive(pid: u32) -> bool {
    let Some(pid) = pid_t(pid) else { return false };
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) }
}

pub(super) fn interrupt(pid: u32) -> crate::Result<()> {
    let pid = pid_t(pid).ok_or_else(|| crate::Error::Os(format!("no process {pid}")))?;
    // SAFETY: a plain signal.
    if unsafe { libc::kill(pid, libc::SIGINT) } == 0 { Ok(()) } else { Err(io::Error::last_os_error().into()) }
}

/// A program's output.
pub(super) fn output(program: &str, args: &[&str]) -> io::Result<String> {
    let output = Command::new(program).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output()?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub(super) fn list() -> crate::Result<Vec<Process>> {
    Ok(super::parse_ps(&output("ps", &["-axo", "pid=,rss=,comm="])?))
}

pub(super) fn threads(pid: u32) -> Option<u32> {
    os::threads(pid)
}

pub(super) fn handles(pid: u32) -> Option<u32> {
    os::handles(pid)
}

pub(super) fn listening_pid(port: u16) -> Option<u32> {
    os::listening_pid(port)
}

pub(super) fn identity(pid: u32) -> Option<super::Identity> {
    let output = Command::new("ps")
        .args(["-ww", "-o", "lstart=", "-o", "command=", "-p", &pid.to_string()])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    super::parse_identity(&String::from_utf8_lossy(&output.stdout))
}

pub(super) fn foreground(pid: u32) -> Option<super::Foreground> {
    os::foreground(pid)
}

pub(super) fn signal(status: ExitStatus) -> Option<i32> {
    status.signal()
}

pub(super) fn signal_name(signal: i32) -> Option<&'static str> {
    Some(match signal {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGILL => "SIGILL",
        libc::SIGTRAP => "SIGTRAP",
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGFPE => "SIGFPE",
        libc::SIGKILL => "SIGKILL",
        libc::SIGUSR1 => "SIGUSR1",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGUSR2 => "SIGUSR2",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGALRM => "SIGALRM",
        libc::SIGTERM => "SIGTERM",
        libc::SIGXCPU => "SIGXCPU",
        libc::SIGXFSZ => "SIGXFSZ",
        libc::SIGSYS => "SIGSYS",
        _ => return None,
    })
}

pub(super) fn exit_status(code: i32) -> ExitStatus {
    ExitStatus::from_raw((code & 0xff) << 8)
}

pub(super) fn is_elevated() -> bool {
    // SAFETY: an argument-less query.
    unsafe { libc::geteuid() == 0 }
}

pub(super) fn can_elevate() -> bool {
    false
}

pub(super) fn relaunch_elevated(_args: &[OsString], _refused: &str) -> crate::Result<()> {
    Err(crate::Error::Unsupported("dove runs as the user here, never as root"))
}

/// A Unix program always has its terminal's streams.
pub(super) fn attach_parent_console() {}

/// No system shows a box for a program that can't start.
pub(super) fn silence_error_boxes() {}

pub(super) fn let_children_take_ctrl_c() {}

/// Output is UTF-8 or nothing in particular: no fallback.
pub(super) fn console_decode(_bytes: &[u8]) -> Option<String> {
    None
}

/// Other Unix systems: no way to list a group's members, so no census.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod other {
    pub(super) struct Group;

    pub(super) fn group() -> Group {
        Group
    }

    pub(super) fn count_group(_pgid: libc::pid_t) -> Option<usize> {
        None
    }

    pub(super) fn census(_pgid: libc::pid_t, _group: &Group) -> Option<super::Census> {
        None
    }

    pub(super) fn threads(_pid: u32) -> Option<u32> {
        None
    }

    pub(super) fn handles(_pid: u32) -> Option<u32> {
        None
    }

    pub(super) fn foreground(_pid: u32) -> Option<super::super::Foreground> {
        None
    }

    pub(super) fn listening_pid(port: u16) -> Option<u32> {
        super::output("lsof", &["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-t"])
            .ok()?
            .lines()
            .find_map(|line| line.trim().parse().ok())
    }
}
