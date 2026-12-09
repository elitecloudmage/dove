//! Running processes: trees killed together (Job Object / process group),
//! alive checks, Ctrl+C, listing, counts, the port a process listens on, exit
//! names, elevation, the parent console, and whether a program waits on the
//! stdin dove gives it ([`Stdin`]).

use std::{
    ffi::OsString,
    io,
    process::{Child, Command, ExitStatus},
    time::Duration,
};

mod stdin;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
use unix as imp;
#[cfg(windows)]
use windows as imp;

pub use stdin::Stdin;

/// A spawned command and every process it starts, as one unit that can be
/// counted and killed; dropping it kills them all.
///
/// - **Windows:** a Job Object that kills its processes when closed. The
///   child is created suspended ([`ProcessTree::prepare`]); [`ProcessTree::adopt`]
///   assigns it to the job and only then resumes it, so nothing it starts can
///   escape the job.
/// - **Unix:** the child leads a new process group; the group is sent SIGKILL.
pub struct ProcessTree(imp::Tree);

impl ProcessTree {
    /// Prepares `command` so its child can be adopted: suspended and without
    /// a console window on Windows, leading a process group of its own on
    /// Unix. Set no creation flags on `command` after this.
    pub fn prepare(command: &mut Command) -> &mut Command {
        imp::Tree::prepare(command);
        command
    }

    /// Takes over `child`, spawned from a command [`prepare`](Self::prepare)d.
    pub fn adopt(child: &Child) -> io::Result<Self> {
        imp::Tree::adopt(child).map(ProcessTree)
    }

    /// Takes over the child with id `pid` (spawned from a prepared command and
    /// not yet waited for), for a child that isn't a `std` one (Tokio's).
    pub fn adopt_pid(pid: u32) -> io::Result<Self> {
        imp::Tree::adopt_pid(pid).map(ProcessTree)
    }

    /// Kills every process in the tree.
    pub fn kill(&self) {
        self.0.kill();
    }

    /// How many processes are still running in the tree (console hosts
    /// excluded); `None` when some are but that can't be told.
    pub fn live_count(&self) -> Option<usize> {
        self.0.live_count()
    }

    /// The tree's processes now and the work done in it so far; `None` where
    /// the platform can't list them, or can't ask one of them what it used.
    pub fn census(&self) -> Option<Census> {
        self.0.census()
    }

    /// What the tree has started in all, where the platform counts it
    /// (Windows, where starting a program is slow).
    pub fn spawned(&self) -> Option<Spawned> {
        self.0.spawned()
    }

    /// Kill the tree when dove exits, even by `std::process::exit` or a
    /// path that skips dropping it. On Windows that is the Job Object's
    /// nature (the job closes with dove); on Unix the group is remembered and
    /// killed by an `atexit` hook, until the tree is dropped.
    pub fn kill_at_exit(&self) {
        self.0.kill_at_exit();
    }
}

impl Drop for ProcessTree {
    fn drop(&mut self) {
        self.0.kill();
        self.0.release();
    }
}

impl std::fmt::Debug for ProcessTree {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessTree").finish_non_exhaustive()
    }
}

/// What a tree started over its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spawned {
    /// Processes, the first one included.
    pub count: u64,
    /// CPU time (user and kernel) of all of them together.
    pub cpu: Duration,
}

/// A look at a tree's processes: who runs in it, and the work done so far.
/// Two looks tell whether it worked in between ([`Census::worked_since`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Census {
    /// The processes running in it, in ascending order.
    pub pids: Vec<u32>,
    /// CPU time (user and kernel): on Windows of every process the tree
    /// ever held, on Unix of those running now. On Unix the tree is the
    /// command's process group: what a process does after it left the
    /// group (a daemon that started a session of its own) is not counted.
    pub cpu: Duration,
    /// Processes started in all, where the platform counts them (Windows).
    pub started: Option<u64>,
    /// One of them is stopped by a signal (Unix), as a process is that
    /// reads the terminal from the background.
    pub stopped: bool,
}

impl Census {
    /// The share of one core a program at rest may use (timers, a poll
    /// loop) and still count as idle.
    const IDLE_CPU: f64 = 0.05;

    /// Whether the tree worked between `before` and this look, taken
    /// `apart` later: its processes changed, or it used more CPU time than
    /// a program at rest does.
    pub fn worked_since(&self, before: &Census, apart: Duration) -> bool {
        self.pids != before.pids
            || self.started != before.started
            || self.cpu < before.cpu
            || (self.cpu - before.cpu).as_secs_f64() > apart.as_secs_f64() * Self::IDLE_CPU
    }
}

/// Kill process `pid` and every process it started: on Windows the tree of
/// its children (`taskkill /T /F`), on Unix the process group it leads, or
/// `pid` alone when it leads none: SIGTERM, then SIGKILL when it hasn't
/// ended a few seconds later (from a thread of its own: this returns at once).
pub fn kill_tree(pid: u32) {
    imp::kill_tree(pid);
}

/// Whether process `pid` runs. One that can't be asked (another user's)
/// counts as running; a reused pid reads as running too.
pub fn alive(pid: u32) -> bool {
    imp::alive(pid)
}

/// Ask process `pid` to stop as Ctrl+C would: a console Ctrl+C event on
/// Windows (the process must have a console of its own, as one started
/// [`crate::spawn::quiet`] has), SIGINT on Unix.
pub fn interrupt(pid: u32) -> crate::Result<()> {
    imp::interrupt(pid)
}

/// A running process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    /// The program's file name (`git.exe`, `git`).
    pub name: String,
    /// Resident memory in KiB, when known.
    pub memory_kb: Option<u64>,
}

/// The processes running on this machine, in no particular order.
pub fn list() -> crate::Result<Vec<Process>> {
    imp::list()
}

/// How many threads process `pid` runs; `None` when that can't be read.
pub fn threads(pid: u32) -> Option<u32> {
    imp::threads(pid)
}

/// How many handles (Windows) or open file descriptors (Unix) process `pid`
/// holds; `None` when that can't be read.
pub fn handles(pid: u32) -> Option<u32> {
    imp::handles(pid)
}

/// The process listening on TCP `port` on this machine; `None` when none
/// does or it can't be told (another user's, on Unix). Blocking.
pub fn listening_pid(port: u16) -> Option<u32> {
    imp::listening_pid(port)
}

/// What tells a process from a later one that reuses its pid: when it
/// started, and its command line (on Windows its program's path). Two
/// reads of one process give the same identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    /// When it started, as the system says it (opaque: compared only).
    pub started: String,
    pub command: String,
}

/// Process `pid`'s [`Identity`]; `None` when it is gone or can't be
/// asked. Blocking (on Unix it asks `ps`).
pub fn identity(pid: u32) -> Option<Identity> {
    imp::identity(pid)
}

/// Who holds the terminal a shell runs in ([`foreground`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Foreground {
    /// The shell's own process group: it waits at its prompt (its helpers
    /// and background jobs don't hold the terminal).
    Shell,
    /// Another process group, led by this process: a command the shell runs.
    Job(u32),
}

/// Who holds the terminal (its foreground process group) that process `pid`,
/// a shell, runs in. `None` when that can't be told: `pid` is gone or has no
/// terminal, or on Windows, whose consoles have no foreground group.
/// Blocking: reads the process table.
pub fn foreground(pid: u32) -> Option<Foreground> {
    imp::foreground(pid)
}

/// [`Foreground`] from a shell's process `group` and its terminal's
/// foreground group (`terminal`, not positive when it has none).
#[cfg(any(unix, test))]
fn foreground_of(group: i64, terminal: i64) -> Option<Foreground> {
    match terminal {
        ..=0 => None,
        _ if terminal == group => Some(Foreground::Shell),
        _ => u32::try_from(terminal).ok().map(Foreground::Job),
    }
}

/// A process's group and its terminal's foreground group from its
/// `/proc/<pid>/stat` line: `pid (comm) state ppid pgrp session tty tpgid
/// ...`, where comm may hold spaces and parentheses.
#[cfg(any(target_os = "linux", test))]
fn stat_groups(stat: &str) -> Option<(i64, i64)> {
    let fields: Vec<&str> = stat[stat.rfind(')')? + 1..].split_whitespace().collect();
    Some((fields.get(2)?.parse().ok()?, fields.get(5)?.parse().ok()?))
}

/// How a process ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    Success,
    /// An exit code.
    Code(i32),
    /// Windows: an NTSTATUS in the error or debugger range (an access
    /// violation, a stack overflow), with its meaning when known.
    Crash { status: u32, name: Option<&'static str> },
    /// Unix: killed by a signal, with its name when known.
    Signal { number: i32, name: Option<&'static str> },
    /// No code and no signal.
    Unknown,
}

/// How `status` ended its process.
pub fn ended(status: ExitStatus) -> Ended {
    if status.success() {
        return Ended::Success;
    }
    if let Some(number) = imp::signal(status) {
        return Ended::Signal { number, name: signal_name(number) };
    }
    match status.code() {
        Some(code) if cfg!(windows) => crash(code).unwrap_or(Ended::Code(code)),
        Some(code) => Ended::Code(code),
        None => Ended::Unknown,
    }
}

/// Exit code `code` read as a Windows NTSTATUS: an [`Ended::Crash`] when it
/// is in the error range (or a breakpoint or single step). Any OS can ask.
pub fn crash(code: i32) -> Option<Ended> {
    let status = code as u32;
    (status & 0xC000_0000 == 0xC000_0000 || matches!(status, 0x8000_0003 | 0x8000_0004))
        .then(|| Ended::Crash { status, name: ntstatus_name(status) })
}

fn ntstatus_name(status: u32) -> Option<&'static str> {
    Some(match status {
        0x8000_0003 => "breakpoint",
        0x8000_0004 => "single step",
        0xC000_0005 => "access violation",
        0xC000_0017 => "out of memory",
        0xC000_001D => "illegal instruction",
        0xC000_008C => "array bounds exceeded",
        0xC000_008E => "floating-point division by zero",
        0xC000_0094 => "integer division by zero",
        0xC000_0095 => "integer overflow",
        0xC000_00FD => "stack overflow",
        0xC000_013A => "interrupted by Ctrl+C",
        0xC000_0135 => "a required DLL was not found",
        0xC000_0139 => "a DLL entry point was not found",
        0xC000_0142 => "a DLL failed to initialize",
        0xC000_0409 => "stack buffer overrun or fail-fast exit",
        0xC000_0374 => "heap corruption",
        _ => return None,
    })
}

/// The name of signal `signal` on this OS (`SIGSEGV`); `None` for one
/// without a common name, and on Windows, which has no signals.
pub fn signal_name(signal: i32) -> Option<&'static str> {
    imp::signal_name(signal)
}

/// An exit status carrying exit code `code`, for a program whose status
/// arrives as a number (a PTY elsewhere).
pub fn exit_status(code: i32) -> ExitStatus {
    imp::exit_status(code)
}

/// Whether dove runs with administrator rights (Windows), or as root.
pub fn is_elevated() -> bool {
    imp::is_elevated()
}

/// Whether dove runs under an administrator account with its rights held
/// back (Windows' limited token), so [`relaunch_elevated`] asks only for a
/// yes, in the same account. A standard account would be asked for another
/// account's password and run as that account. Never off Windows.
pub fn can_elevate() -> bool {
    imp::can_elevate()
}

/// Start this binary again with administrator rights and `args`, through
/// UAC: `Ok` once the elevated copy has started (the caller then exits).
/// When the user says no, `refused` is shown in a message box and an error
/// returned. [`crate::Error::Unsupported`] off Windows, where dove doesn't
/// run as root.
pub fn relaunch_elevated(args: &[OsString], refused: &str) -> crate::Result<()> {
    imp::relaunch_elevated(args, refused)
}

/// Point what dove prints before it exits (`--version`, `--help`) at the
/// terminal it was started from. A Windows release build is a GUI program:
/// started from a prompt it has no standard output or error, and its words
/// would go nowhere. A stream that is redirected (a file, a pipe) stays where
/// it points. Only for a launch that prints and ends: a dove that stayed
/// attached would close with the terminal. A Unix program always has its
/// terminal's streams: nothing to do there.
pub fn attach_parent_console() {
    imp::attach_parent_console();
}

/// Keep Windows' "System Error" boxes off the screen for this process and
/// the programs it starts. Call it in `main` before anything is started.
///
/// When a program cannot start (a DLL it imports is missing, say) Windows
/// shows a dialog in that program's name and keeps the process alive behind
/// it until someone clicks OK. dove starts programs nobody is watching:
/// toolchain detection runs every compiler and debugger it finds with
/// `--version`, and language servers, debug adapters and an agent's own
/// commands are the same. With the error mode set, such a program exits at
/// once with the loader's status (`0xC0000135`) and dove reports it as it
/// reports any tool that doesn't run. Crash dialogs are left alone: a crash
/// still reaches Windows Error Reporting and a just-in-time debugger.
///
/// The mode belongs to the process and children inherit it, so setting it
/// once at startup covers every spawn. A [`crate::spawn::detached`] daemon
/// (the terminal daemon) starts with Windows' default mode instead, so what
/// the user runs in a terminal keeps Windows' own behaviour. Nothing to do
/// on other systems, which have no such dialog.
pub fn silence_error_boxes() {
    imp::silence_error_boxes();
}

/// Let the programs this process starts take Ctrl+C. A process started
/// [`crate::spawn::detached`] (in a new process group) ignores Ctrl+C, and
/// every program it starts inherits that: in the terminal daemon's ConPTY
/// the console's Ctrl+C then reaches the shell and what it runs, and they
/// all pass it by (`ping -t` goes on). The daemon calls this before it
/// starts any terminal. Unix signals don't work that way: nothing to do.
pub fn let_children_take_ctrl_c() {
    imp::let_children_take_ctrl_c();
}

/// `bytes` that are not UTF-8, decoded the way a Windows console program
/// meant them: in the console output code page (the OEM code page when dove
/// has no console, which is what its console children default to), else in
/// the ANSI code page. `None` when neither decodes them cleanly, and on
/// Unix, where output is UTF-8 or nothing in particular.
pub fn console_decode(bytes: &[u8]) -> Option<String> {
    imp::console_decode(bytes)
}

/// The variables the AppImage runtime sets for the program it starts.
#[cfg(all(unix, not(target_os = "macos")))]
const APPIMAGE_VARS: [&str; 4] = ["APPIMAGE", "APPDIR", "ARGV0", "OWD"];

/// Take the AppImage runtime's variables (`APPIMAGE`, `APPDIR`, `ARGV0`,
/// `OWD`) out of this process's environment, so terminals, tasks and agents
/// don't inherit them: zsh, for one, names every command it runs after
/// `ARGV0`. [`appimage`] still knows the image. Nothing to do off Linux.
///
/// Call it first thing in `main`, before any thread starts: it changes the
/// process environment.
pub fn leave_appimage_env() {
    #[cfg(all(unix, not(target_os = "macos")))]
    if std::env::var_os("APPIMAGE").is_some() {
        // Before the variables go.
        let _ = appimage();
        for name in APPIMAGE_VARS {
            // SAFETY: the caller runs this before any other thread starts,
            // so nothing reads the environment while it changes.
            unsafe { std::env::remove_var(name) };
        }
    }
}

/// The AppImage this program runs from: `$APPIMAGE`, when this program is
/// inside the image's mount (`$APPDIR`). Variables another AppImage handed
/// down (dove started from that app's terminal) don't count. Always `None`
/// off Linux.
pub fn appimage() -> Option<&'static std::path::Path> {
    #[cfg(all(unix, not(target_os = "macos")))]
    static IMAGE: std::sync::LazyLock<Option<std::path::PathBuf>> = std::sync::LazyLock::new(|| {
        let exe = std::env::current_exe().ok()?;
        appimage_of(std::env::var_os("APPIMAGE"), std::env::var_os("APPDIR"), &exe).filter(|image| image.is_file())
    });
    #[cfg(all(unix, not(target_os = "macos")))]
    return IMAGE.as_deref();
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    None
}

/// `image` when `exe` is inside `appdir`, the image's mount.
#[cfg(any(all(unix, not(target_os = "macos")), all(unix, test)))]
fn appimage_of(image: Option<OsString>, appdir: Option<OsString>, exe: &std::path::Path) -> Option<std::path::PathBuf> {
    let (image, appdir) = (std::path::PathBuf::from(image?), std::path::PathBuf::from(appdir?));
    (image.is_absolute() && appdir.is_absolute() && exe.starts_with(&appdir)).then_some(image)
}

/// One command line from `args`, quoted the way the C runtime (and Rust's
/// `std::env::args`) splits it back, as UTF-16 without a terminating NUL.
#[cfg(any(windows, test))]
fn command_line(args: &[OsString]) -> Vec<u16> {
    let mut line: Vec<u16> = Vec::new();
    for (ix, arg) in args.iter().enumerate() {
        if ix > 0 {
            line.push(u16::from(b' '));
        }
        quote_into(&mut line, arg);
    }
    line
}

#[cfg(any(windows, test))]
fn quote_into(line: &mut Vec<u16>, arg: &std::ffi::OsStr) {
    #[cfg(windows)]
    let units: Vec<u16> = std::os::windows::ffi::OsStrExt::encode_wide(arg).collect();
    #[cfg(not(windows))]
    let units: Vec<u16> = arg.to_string_lossy().encode_utf16().collect();
    let space = u16::from(b' ');
    let tab = u16::from(b'\t');
    let quote = u16::from(b'"');
    let backslash = u16::from(b'\\');
    if !units.is_empty() && !units.iter().any(|&unit| unit == space || unit == tab || unit == quote) {
        line.extend_from_slice(&units);
        return;
    }
    line.push(quote);
    let mut backslashes = 0;
    for &unit in &units {
        if unit == backslash {
            backslashes += 1;
            continue;
        }
        if unit == quote {
            // Backslashes before a quote are doubled, and the quote escaped.
            line.extend(std::iter::repeat_n(backslash, backslashes * 2 + 1));
        } else {
            line.extend(std::iter::repeat_n(backslash, backslashes));
        }
        backslashes = 0;
        line.push(unit);
    }
    // Backslashes before the closing quote are doubled.
    line.extend(std::iter::repeat_n(backslash, backslashes * 2));
    line.push(quote);
}

/// `tasklist /FO CSV /NH`: `"name","pid","session","#","12,345 K"`.
#[cfg(any(windows, test))]
fn parse_tasklist(text: &str) -> Vec<Process> {
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split("\",\"").map(|field| field.trim_matches('"')).collect();
            let pid = fields.get(1)?.parse().ok()?;
            let memory_kb = fields.get(4).and_then(|memory| {
                let digits: String = memory.chars().filter(char::is_ascii_digit).collect();
                digits.parse().ok()
            });
            Some(Process { pid, name: fields[0].to_owned(), memory_kb })
        })
        .collect()
}

/// `ps -axo pid=,rss=,comm=`: `  123  4567 /usr/bin/thing`.
#[cfg(any(unix, test))]
fn parse_ps(text: &str) -> Vec<Process> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let pid = parts.next()?.parse().ok()?;
            let memory_kb = parts.next()?.parse().ok();
            let command = parts.collect::<Vec<_>>().join(" ");
            let name = command.rsplit('/').next().unwrap_or(&command).to_owned();
            (!name.is_empty()).then_some(Process { pid, name, memory_kb })
        })
        .collect()
}

/// `ps -o lstart= -o command=` (`LC_ALL=C`): `Wed Dec  9 06:36:14 2026
/// python3 -m http.server 8765`; the start is its first five words.
#[cfg(any(unix, test))]
fn parse_identity(text: &str) -> Option<Identity> {
    let line = text.lines().find(|line| !line.trim().is_empty())?.trim();
    let mut rest = line;
    let mut started = Vec::with_capacity(5);
    for _ in 0..5 {
        rest = rest.trim_start();
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        started.push(&rest[..end]);
        rest = &rest[end..];
    }
    let command = rest.trim();
    (!command.is_empty() && started.iter().all(|word| !word.is_empty())).then(|| Identity { started: started.join(" "), command: command.to_owned() })
}

/// The process listening on `port` in `netstat -ano` output, IPv4 or IPv6.
/// A listener is told by its foreign address (`0.0.0.0:0`, `[::]:0`), not
/// by the state's word, which Windows translates (German says `ABHÖREN`).
#[cfg(any(windows, test))]
fn netstat_listener(text: &str, port: u16) -> Option<u32> {
    let suffix = format!(":{port}");
    text.lines().find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        match fields.as_slice() {
            [proto, local, foreign, _, pid] if proto.eq_ignore_ascii_case("TCP") && local.ends_with(&suffix) && foreign.ends_with(":0") => {
                pid.parse().ok()
            }
            _ => None,
        }
    })
}

/// The socket inodes listening on `port` in `/proc/net/tcp` (or `tcp6`)
/// text: `sl local_address rem_address st ... uid timeout inode`, the port in
/// hex after the address, state `0A` for LISTEN.
#[cfg(any(target_os = "linux", test))]
fn proc_net_listeners(text: &str, port: u16) -> Vec<u64> {
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let local = fields.get(1)?;
            let listening = u16::from_str_radix(local.rsplit(':').next()?, 16).ok()? == port && *fields.get(3)? == "0A";
            listening.then(|| fields.get(9)?.parse().ok()).flatten()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_start_and_command_read_as_an_identity() {
        let identity = parse_identity("Wed Dec  9 06:36:14 2026 python3 -m http.server 8765 --bind 127.0.0.1\n").unwrap();
        assert_eq!(identity.started, "Wed Dec 9 06:36:14 2026");
        assert_eq!(identity.command, "python3 -m http.server 8765 --bind 127.0.0.1");
        assert_eq!(parse_identity(""), None, "gone");
        assert_eq!(parse_identity("Wed Dec  9 06:36:14 2026\n"), None, "no command");
    }

    /// A process reads as itself twice, and as something else once a
    /// later one could have its pid.
    #[test]
    fn a_running_process_has_a_stable_identity_until_it_ends() {
        let mut child = std::process::Command::new(if cfg!(windows) { "ping" } else { "sleep" })
            .args(if cfg!(windows) { &["-n", "30", "127.0.0.1"][..] } else { &["30"][..] })
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let first = identity(child.id()).expect("a running child has an identity");
        assert_eq!(identity(child.id()), Some(first.clone()));
        assert!(first.command.to_lowercase().contains(if cfg!(windows) { "ping" } else { "sleep 30" }), "{first:?}");
        child.kill().unwrap();
        child.wait().unwrap();
        assert_ne!(identity(child.id()), Some(first));
    }

    #[test]
    fn a_tree_worked_when_its_processes_changed_or_it_used_real_cpu_time() {
        let census = |pids: &[u32], cpu: u64, started: u64| Census {
            pids: pids.to_vec(),
            cpu: Duration::from_millis(cpu),
            started: Some(started),
            stopped: false,
        };
        let second = Duration::from_secs(1);
        let before = census(&[10, 11], 500, 2);
        assert!(!census(&[10, 11], 500, 2).worked_since(&before, second), "nothing moved");
        assert!(!census(&[10, 11], 540, 2).worked_since(&before, second), "a timer's worth of CPU time is rest");
        assert!(census(&[10, 11], 600, 2).worked_since(&before, second), "a tenth of a core is work");
        assert!(census(&[10, 12], 500, 2).worked_since(&before, second), "another process");
        assert!(census(&[10, 11], 500, 3).worked_since(&before, second), "one came and went in between");
        assert!(census(&[10], 100, 2).worked_since(&before, second), "the CPU time of the one that left went with it");
    }

    #[test]
    fn exit_codes_in_the_ntstatus_error_range_are_crashes() {
        assert_eq!(crash(2), None);
        assert_eq!(crash(-1073741819), Some(Ended::Crash { status: 0xC000_0005, name: Some("access violation") }));
        assert_eq!(crash(0xC000_00FDu32 as i32), Some(Ended::Crash { status: 0xC000_00FD, name: Some("stack overflow") }));
        assert_eq!(crash(0xC000_1234u32 as i32), Some(Ended::Crash { status: 0xC000_1234, name: None }));
        assert_eq!(crash(0x8000_0003u32 as i32), Some(Ended::Crash { status: 0x8000_0003, name: Some("breakpoint") }));
    }

    #[test]
    fn an_exit_code_round_trips_through_an_exit_status() {
        assert_eq!(ended(exit_status(0)), Ended::Success);
        assert_eq!(ended(exit_status(3)), Ended::Code(3));
    }

    #[test]
    fn quoting_round_trips_spaces_quotes_and_trailing_backslashes() {
        let line = |args: &[&str]| {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            String::from_utf16(&command_line(&args)).unwrap()
        };
        assert_eq!(line(&["--new-instance", r"C:\code\kestrel"]), r"--new-instance C:\code\kestrel");
        assert_eq!(line(&[r"C:\My Code\kestrel"]), r#""C:\My Code\kestrel""#);
        // A trailing backslash inside quotes must not escape the closing quote.
        assert_eq!(line(&[r"--cwd=C:\My Code\"]), r#""--cwd=C:\My Code\\""#);
        assert_eq!(line(&[r#"say "hi""#]), r#""say \"hi\"""#);
        assert_eq!(line(&[""]), r#""""#);
    }

    #[test]
    fn reads_tasklist() {
        let text = "\"System Idle Process\",\"0\",\"Services\",\"0\",\"8 K\"\r\n\
                    \"api.exe\",\"4312\",\"Console\",\"1\",\"123,456 K\"\r\n";
        assert_eq!(parse_tasklist(text), [
            Process { pid: 0, name: "System Idle Process".into(), memory_kb: Some(8) },
            Process { pid: 4312, name: "api.exe".into(), memory_kb: Some(123_456) },
        ]);
    }

    #[test]
    fn reads_ps() {
        let text = "    1  1024 /sbin/launchd\n  812 52000 /Applications/Thing.app/Contents/MacOS/Thing Helper\n";
        let list = parse_ps(text);
        assert_eq!(list[0].name, "launchd");
        assert_eq!(list[1].pid, 812);
        assert_eq!(list[1].name, "Thing Helper");
        assert_eq!(list[1].memory_kb, Some(52000));
    }

    #[test]
    fn netstat_names_the_listener() {
        let text = "
Active Connections

  Proto  Local Address          Foreign Address        State           PID
  TCP    0.0.0.0:135            0.0.0.0:0              LISTENING       1112
  TCP    127.0.0.1:51730        127.0.0.1:5173         ESTABLISHED     900
  TCP    [::1]:5173             [::]:0                 LISTENING       4412
";
        assert_eq!(netstat_listener(text, 5173), Some(4412));
        assert_eq!(netstat_listener(text, 135), Some(1112));
        assert_eq!(netstat_listener(text, 8080), None);
    }

    #[test]
    fn netstat_names_the_listener_in_any_language() {
        let text = "
  Proto  Lokale Adresse         Remoteadresse          Status           PID
  TCP    127.0.0.1:51730        127.0.0.1:5173         HERGESTELLT     900
  TCP    0.0.0.0:5173           0.0.0.0:0              ABH\u{d6}REN         4412
";
        assert_eq!(netstat_listener(text, 5173), Some(4412));
    }

    #[test]
    fn proc_net_tcp_names_the_listening_sockets() {
        let text = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   \
                    0: 0100007F:1435 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 48151 1 0000000000000000 100 0 0 10 0\n   \
                    1: 0100007F:C8A2 0100007F:1435 01 00000000:00000000 00:00000000 00000000  1000        0 62342 1 0000000000000000 20 4 30 10 -1\n   \
                    2: 00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 1234 1 0000000000000000 100 0 0 10 0\n";
        assert_eq!(proc_net_listeners(text, 5173), [48151]);
        assert_eq!(proc_net_listeners(text, 22), [1234]);
        assert!(proc_net_listeners(text, 51362).is_empty(), "a connection, not a listener");
    }

    #[test]
    fn this_process_is_alive_and_a_made_up_one_is_not() {
        assert!(alive(std::process::id()));
        assert!(!alive(4_000_000_000), "no such process");
    }

    #[test]
    fn this_process_is_listed_with_its_threads_and_handles() {
        let me = std::process::id();
        assert!(list().unwrap().iter().any(|process| process.pid == me));
        assert!(threads(me).is_some_and(|threads| threads >= 1));
        assert!(handles(me).is_some_and(|handles| handles >= 1));
    }

    #[test]
    fn a_tree_is_killed_with_everything_it_started() {
        // What the child starts lives until the kill, however slow the
        // machine: `more` waits on the stdin this test holds open, `sleep`
        // (stdin is /dev/null for a background job) for 60 seconds. `more`
        // by its full path: a CI runner's cmd once couldn't find it on PATH.
        let mut command = if cfg!(windows) {
            let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").expect("Windows sets SystemRoot"));
            let mut command = Command::new("cmd");
            command.args(["/D", "/C"]).arg(system.join("System32").join("more.com"));
            command
        } else {
            let mut command = Command::new("sh");
            command.args(["-c", "sleep 60 & wait"]);
            command
        };
        command.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null());
        let mut child = ProcessTree::prepare(&mut command).spawn().unwrap();
        let tree = ProcessTree::adopt(&child).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let census = loop {
            let census = tree.census();
            if census.as_ref().is_some_and(|census| census.pids.len() >= 2) {
                break census;
            }
            assert!(std::time::Instant::now() < deadline, "the child started nothing: {census:?}");
            std::thread::sleep(Duration::from_millis(50));
        };
        tree.kill();
        child.wait().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while tree.live_count() != Some(0) {
            assert!(std::time::Instant::now() < deadline, "still running after a kill: {census:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// A wait looks at its tree several times a second, so on Linux most
    /// looks read only the members known and what they started: a process
    /// started between two looks is in the next one, one that ended is not.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_census_follows_what_the_tree_starts_and_ends() {
        use std::{process::Stdio, time::Instant};
        let mut command = Command::new("sh");
        command
            .args(["-c", "sleep 1; sleep 30 & sleep 30 & wait"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = ProcessTree::prepare(&mut command).spawn().unwrap();
        let tree = ProcessTree::adopt(&child).unwrap();
        let until = |what: &str, done: &dyn Fn(&Census) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let census = tree.census().expect("the group can be listed here");
                if done(&census) {
                    return census;
                }
                assert!(Instant::now() < deadline, "{what}: {census:?}");
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        let leader = child.id();
        let first = until("the shell and its first sleep", &|census| census.pids.len() == 2 && census.pids.contains(&leader));
        let later = until("the shell and the two sleeps it started next", &|census| census.pids.len() == 3);
        assert!(later.pids.contains(&leader), "{later:?}");
        let ended = first.pids.iter().filter(|pid| !later.pids.contains(pid)).count();
        assert_eq!(ended, 1, "the first sleep ended: {first:?}, then {later:?}");
        tree.kill();
        let _ = child.wait();
    }

    /// The shell leads its group: `kill_tree` ends it and the `sleep` it
    /// started. A process that leads no group is ended alone.
    #[cfg(unix)]
    #[test]
    fn kill_tree_ends_the_group_a_process_leads_or_the_process_alone() {
        use std::{process::Stdio, time::Instant};
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 60 & wait"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = ProcessTree::prepare(&mut command).spawn().unwrap();
        let tree = ProcessTree::adopt(&child).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while tree.live_count().is_none_or(|count| count < 2) {
            assert!(Instant::now() < deadline, "the shell started nothing");
            std::thread::sleep(Duration::from_millis(50));
        }
        kill_tree(child.id());
        assert!(matches!(ended(child.wait().unwrap()), Ended::Signal { name: Some("SIGTERM"), .. }));
        let deadline = Instant::now() + Duration::from_secs(20);
        while tree.live_count() != Some(0) {
            assert!(Instant::now() < deadline, "the sleep outlived kill_tree");
            std::thread::sleep(Duration::from_millis(50));
        }

        let mut alone = Command::new("sleep").arg("60").stdin(Stdio::null()).spawn().unwrap();
        kill_tree(alone.id());
        assert!(matches!(ended(alone.wait().unwrap()), Ended::Signal { name: Some("SIGTERM"), .. }));
    }

    #[cfg(unix)]
    #[test]
    fn interrupt_is_a_ctrl_c() {
        let mut child = Command::new("sleep").arg("60").stdin(std::process::Stdio::null()).spawn().unwrap();
        interrupt(child.id()).unwrap();
        assert!(matches!(ended(child.wait().unwrap()), Ended::Signal { name: Some("SIGINT"), .. }));
        assert!(interrupt(0).is_err(), "no process 0");
    }

    /// macOS asks `lsof`, Linux reads `/proc`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_process_listening_on_a_port_is_found() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_eq!(listening_pid(port), Some(std::process::id()));
    }

    #[cfg(unix)]
    #[test]
    fn kill_tree_ends_a_program_that_ignores_sigterm() {
        use std::{os::unix::process::ExitStatusExt as _, process::Stdio};
        let mut command = Command::new("sh");
        // `trap '' TERM` ignores SIGTERM in the shell and in the sleeps it starts.
        command.args(["-c", "trap '' TERM; echo ready; while :; do sleep 0.1; done"]).stdin(Stdio::null()).stdout(Stdio::piped());
        crate::spawn::own_group(&mut command);
        let mut child = command.spawn().unwrap();
        let mut ready = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(child.stdout.take().unwrap()), &mut ready).unwrap();
        kill_tree(child.id());
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            assert!(std::time::Instant::now() < deadline, "still running after SIGTERM and the grace");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(status.signal(), Some(libc::SIGKILL), "{status:?}");
    }

    #[test]
    fn netstat_of_every_protocol_names_a_listener_on_ipv6_only() {
        let text = "
  Proto  Local Address          Foreign Address        State           PID
  TCP    0.0.0.0:135            0.0.0.0:0              LISTENING       1112
  UDP    0.0.0.0:5173           *:*                                    700
  TCP    [::1]:5173             [::]:0                 LISTENING       4412
  UDP    [::]:5353              *:*                                    800
";
        assert_eq!(netstat_listener(text, 5173), Some(4412));
        assert_eq!(netstat_listener(text, 5353), None);
    }

    #[test]
    fn the_terminal_is_the_shells_unless_another_group_holds_it() {
        assert_eq!(foreground_of(4242, 4242), Some(Foreground::Shell));
        assert_eq!(foreground_of(4242, 4300), Some(Foreground::Job(4300)));
        // No terminal.
        assert_eq!(foreground_of(4242, -1), None);
        assert_eq!(foreground_of(4242, 0), None);
        let stat = "4242 (my (odd) name) S 1 4242 4242 34816 4300 4194304 120 0 0 0 31 12";
        assert_eq!(stat_groups(stat), Some((4242, 4300)));
        assert_eq!(stat_groups("4242 (zsh) S 1"), None);
    }

    /// A real shell on a terminal of its own: at its prompt it holds the
    /// terminal, whatever its prompt shows; a command it runs takes it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_shell_holds_its_terminal_until_it_runs_a_command() {
        use std::{
            io::{Read as _, Write as _},
            os::{
                fd::{FromRawFd as _, OwnedFd},
                unix::process::CommandExt as _,
            },
            process::Stdio,
            time::Instant,
        };
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: two out-pointers; no name, settings or size asked for.
        let opened =
            unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) };
        assert_eq!(opened, 0, "{}", io::Error::last_os_error());
        // SAFETY: both were just opened, and nothing else owns them.
        let (master, slave) = unsafe { (std::fs::File::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        let mut command = Command::new("sh");
        command
            .arg("-i")
            .env_remove("ENV")
            .env("PS1", "➜  dove git:(main) ✗ ")
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        // SAFETY: between fork and exec only `setsid` and `ioctl`, which are
        // async-signal-safe: the shell leads a session whose terminal is the
        // new one, as a terminal emulator's shell does.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut shell = command.spawn().unwrap();
        let mut reader = master.try_clone().unwrap();
        // The shell's output is read, so it never waits to write.
        std::thread::spawn(move || {
            let mut buffer = [0; 1024];
            while reader.read(&mut buffer).is_ok_and(|read| read > 0) {}
        });
        let until = |what: &str, done: &dyn Fn(Option<Foreground>) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let found = foreground(shell.id());
                if done(found) {
                    return found;
                }
                assert!(Instant::now() < deadline, "{what}: {found:?}");
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        until("the shell at its prompt", &|found| found == Some(Foreground::Shell));
        (&master).write_all(b"sleep 30\n").unwrap();
        let job = until("the command it runs", &|found| matches!(found, Some(Foreground::Job(_))));
        let Some(Foreground::Job(job)) = job else { unreachable!() };
        assert_ne!(job, shell.id());
        // SAFETY: plain calls; the group and the shell are this test's.
        unsafe {
            libc::kill(-libc::pid_t::try_from(job).unwrap(), libc::SIGKILL);
        }
        let _ = shell.kill();
        let _ = shell.wait();
    }

    #[test]
    #[cfg(unix)]
    fn only_the_appimage_dove_runs_from_counts() {
        let image = || Some(OsString::from("/home/me/Apps/dove.AppImage"));
        let mount = || Some(OsString::from("/tmp/.mount_doveAb12"));
        let inside = std::path::Path::new("/tmp/.mount_doveAb12/usr/bin/dove");
        assert_eq!(appimage_of(image(), mount(), inside), Some("/home/me/Apps/dove.AppImage".into()));
        // Another app's image, handed down to a dove installed elsewhere.
        assert_eq!(appimage_of(image(), mount(), std::path::Path::new("/opt/dove/bin/dove")), None);
        assert_eq!(appimage_of(image(), None, inside), None);
        assert_eq!(appimage_of(None, mount(), inside), None);
    }
}
