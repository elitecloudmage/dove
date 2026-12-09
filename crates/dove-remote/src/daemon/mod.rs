//! The persistence daemon: `dove --daemon` owns terminal PTYs so shells keep
//! running, with their scrollback, while no dove window is open.
//!
//! Each dove build has its own daemon in its own dir (`<root>/<build>/`, see
//! [`install`]), running from a copy of dove kept there, so the app's exe
//! stays free to be replaced, and a daemon only ever talks to the build that
//! started it: the hello carries the build, and another build is refused.
//! A newer build starts its own daemon for new sessions; sessions an older
//! build's daemon still owns are reattached through that daemon, which
//! exits once it has been idle (no running shells, no connections).
//!
//! The daemon listens on 127.0.0.1 and advertises itself through a state file
//! (`daemon-v<protocol>.json`: port, auth token, pid, protocol version,
//! whether it runs as administrator) in its dir; only the user can read it,
//! so only the user can connect. dove holds one control [`Client`]
//! connection and one connection per [`Attachment`].
//!
//! The daemon only ever runs with the user's own rights: on Windows a dove
//! that runs as administrator keeps its terminals itself (see [`usable`]),
//! and a dove only uses a daemon that runs with the same rights as it does.

mod client;
mod protocol;
mod pty;
mod ring;
mod server;
#[cfg(test)]
mod tests;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub use client::{AttachEvent, AttachLink, Attachment, Client, DaemonInfo};
pub use protocol::{PROTOCOL_VERSION, SessionInfo, SpawnSpec};
pub use server::ServerHandle;

/// The daemon exits after this long with no running shells (sessions whose
/// program exited don't count) and no connections.
const IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Socket write timeout on both sides (a stalled peer is dropped after it),
/// and the connect / hello timeout.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// `<local data dir>/dove/daemon`.
pub fn default_state_dir() -> PathBuf {
    dove_home::data_local_dir().unwrap_or_else(std::env::temp_dir).join("dove").join("daemon")
}

/// Runs the daemon for the build `state_dir` is for (see [`install`]) until
/// it has been idle (no running shells, no connections) for 10 minutes. Returns at
/// once if that daemon already answers.
pub fn run(state_dir: &Path) -> io::Result<()> {
    usable()?;
    if Client::connect(state_dir).is_ok() {
        log::info!("daemon: one is already running in {}", state_dir.display());
        return Ok(());
    }
    // Started in a process group of its own, which ignores Ctrl+C: its
    // terminals' shells and commands must not inherit that.
    dove_os::process::let_children_take_ctrl_c();
    ServerHandle::start_with(state_dir, IDLE_TIMEOUT)?.finish();
    Ok(())
}

/// Whether this dove may start or use a daemon: not on Windows while it runs
/// as administrator. Its terminals are then its own, and end when it closes.
pub fn usable() -> io::Result<()> {
    usable_with(cfg!(windows), dove_os::process::is_elevated)
}

/// [`usable`] for a dove on Windows (`windows`) with these rights; they are
/// only looked up on Windows.
fn usable_with(windows: bool, elevated: impl FnOnce() -> bool) -> io::Result<()> {
    if windows && elevated() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "Dove runs as administrator"));
    }
    Ok(())
}

/// Whether a dove whose rights are `ours` (administrator or not) may use a
/// daemon whose state file records `recorded`: only one with the same rights.
/// A state file from before daemons recorded it says nothing: on Windows that
/// daemon may run as administrator (dove used to start it so) and isn't
/// used; elsewhere it is, as before.
fn same_rights(recorded: Option<bool>, ours: bool, windows: bool) -> bool {
    match recorded {
        Some(elevated) => elevated == ours,
        None => !windows,
    }
}

/// The build a daemon dir is for: its name.
fn build_of(state_dir: &Path) -> String {
    state_dir.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

/// A build's daemon dir, ready to start its daemon from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    /// The build: a hash of the exe's size and modification time.
    pub build: String,
    /// `<root>/<build>`: the state dir to connect to.
    pub dir: PathBuf,
    /// The copy of dove the daemon runs from.
    pub exe: PathBuf,
}

/// The build of `exe` (16 hex digits): FNV-1a over its size, modification
/// time and the protocol version. Cheap, and changes with every rebuild.
pub fn build_id(exe: &Path) -> io::Result<String> {
    let meta = std::fs::metadata(exe)?;
    let modified = meta.modified()?.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let bytes = [&meta.len().to_le_bytes()[..], &modified.to_le_bytes(), &PROTOCOL_VERSION.to_le_bytes()].concat();
    for byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    Ok(format!("{hash:016x}"))
}

/// Give `exe`'s build a daemon dir under `root` with a copy of `exe` to run
/// from (copied once per build), and remove the dirs of older builds whose
/// daemons are gone.
pub fn install(root: &Path, exe: &Path) -> io::Result<Installed> {
    let build = build_id(exe)?;
    let dir = root.join(&build);
    std::fs::create_dir_all(&dir)?;
    let name = exe.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "exe has no file name"))?;
    let copy = dir.join(name);
    let len = std::fs::metadata(exe)?.len();
    if std::fs::metadata(&copy).map(|meta| meta.len()).ok() != Some(len) {
        // Copy beside it, then rename: a daemon never starts from half a file.
        let partial = dir.join(format!("{}.{}.partial", name.to_string_lossy(), std::process::id()));
        std::fs::copy(exe, &partial)?;
        if let Err(err) = std::fs::rename(&partial, &copy) {
            let _ = std::fs::remove_file(&partial);
            // Another dove of this build copied it first.
            if std::fs::metadata(&copy).map(|meta| meta.len()).ok() != Some(len) {
                return Err(err);
            }
        }
    }
    for other in builds(root) {
        if other != dir && !daemon_alive(&other) {
            // A daemon still running from its copy keeps it locked; that
            // dir goes the next time.
            let _ = std::fs::remove_dir_all(&other);
        }
    }
    Ok(Installed { build, dir, exe: copy })
}

/// The daemon dirs under `root`.
pub fn builds(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_dir()
                && path
                    .file_name()
                    .is_some_and(|name| name.len() == 16 && name.to_string_lossy().chars().all(|ch| ch.is_ascii_hexdigit()))
        })
        .collect();
    dirs.sort();
    dirs
}

/// Whether the daemon of `state_dir` looks alive: a state file there, of
/// whichever protocol version wrote it, names a running process. A daemon
/// of an older protocol keeps its dir while it runs.
pub fn daemon_alive(state_dir: &Path) -> bool {
    /// The one field every protocol version's state file has.
    #[derive(Deserialize)]
    struct Pid {
        pid: u32,
    }
    let Ok(entries) = std::fs::read_dir(state_dir) else { return false };
    entries.flatten().filter(|entry| is_state_file(&entry.file_name().to_string_lossy())).any(|entry| {
        std::fs::read(entry.path())
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Pid>(&bytes).ok())
            .is_some_and(|state| dove_os::process::alive(state.pid))
    })
}

/// `daemon-v<protocol>.json`, of any protocol version.
fn is_state_file(name: &str) -> bool {
    name.strip_prefix("daemon-v")
        .and_then(|rest| rest.strip_suffix(".json"))
        .is_some_and(|version| !version.is_empty() && version.bytes().all(|byte| byte.is_ascii_digit()))
}

#[derive(Debug, Serialize, Deserialize)]
struct StateFile {
    port: u16,
    token: String,
    pid: u32,
    version: u32,
    started_ms: u64,
    /// Whether the daemon runs as administrator; `None` in a file written
    /// before daemons recorded it (see [`same_rights`]).
    #[serde(default)]
    elevated: Option<bool>,
}

fn state_path(state_dir: &Path) -> PathBuf {
    state_dir.join(format!("daemon-v{PROTOCOL_VERSION}.json"))
}

fn read_state(state_dir: &Path) -> io::Result<StateFile> {
    let bytes = std::fs::read(state_path(state_dir))?;
    serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Writes via a temp file and a rename, so a client never reads half a file.
fn write_state(state_dir: &Path, state: &StateFile) -> io::Result<()> {
    std::fs::create_dir_all(state_dir)?;
    let tmp = state_path(state_dir).with_extension(format!("{}.tmp", std::process::id()));
    let json = serde_json::to_vec_pretty(state).map_err(io::Error::other)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    // The token is the only thing between other local users and the user's
    // shells.
    dove_os::paths::owner_only(&mut options);
    let written = (|| {
        use std::io::Write;
        // A leftover from a crash would keep its old permissions.
        let _ = std::fs::remove_file(&tmp);
        let mut file = options.open(&tmp)?;
        file.write_all(&json)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, state_path(state_dir))
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Removes the state file if it is still ours (a newer daemon may have
/// replaced it).
fn remove_state(state_dir: &Path, token: &str) {
    if read_state(state_dir).is_ok_and(|state| state.token == token) {
        let _ = std::fs::remove_file(state_path(state_dir));
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// The daemon's locks guard plain data that stays consistent even if a
/// holder panicked, so poisoning is ignored rather than spread.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
