use std::{
    ffi::OsString,
    io, iter, mem,
    os::windows::{
        ffi::{OsStrExt as _, OsStringExt as _},
        io::AsRawHandle as _,
        process::{CommandExt as _, ExitStatusExt as _},
    },
    process::{Child, Command, ExitStatus, Stdio},
    ptr,
};

use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, GetLastError, HANDLE, INVALID_HANDLE_VALUE, STILL_ACTIVE},
    Globalization::{GetACP, GetOEMCP, MB_ERR_INVALID_CHARS, MultiByteToWideChar},
    Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_ELEVATION_TYPE, TOKEN_QUERY, TokenElevation, TokenElevationType,
        TokenElevationTypeLimited,
    },
    System::{
        Console::{
            ATTACH_PARENT_PROCESS, AttachConsole, CTRL_C_EVENT, FreeConsole, GenerateConsoleCtrlEvent, GetConsoleOutputCP,
            GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetConsoleCtrlHandler, SetStdHandle,
        },
        Diagnostics::{
            Debug::{GetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOOPENFILEERRORBOX, SetErrorMode},
            ToolHelp::{CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next},
        },
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
            JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
            JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
            TerminateJobObject,
        },
        Threading::{
            CREATE_NO_WINDOW, CREATE_SUSPENDED, GetCurrentProcess, GetExitCodeProcess, GetProcessHandleCount, OpenProcess,
            OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA, PROCESS_SUSPEND_RESUME,
            PROCESS_TERMINATE, QueryFullProcessImageNameW,
        },
    },
    UI::{
        Shell::ShellExecuteW,
        WindowsAndMessaging::{MB_ICONWARNING, MB_OK, MessageBoxW, SW_SHOWNORMAL},
    },
};

use super::{Census, Process, Spawned};

// Resumes every thread of a process; ntdll's, as Windows has no documented
// call for it short of a snapshot of every thread on the system (which costs
// a fifth of a second on a busy machine, per command).
#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn NtResumeProcess(process: HANDLE) -> i32;
}

/// A command's Job Object.
pub(super) struct Tree {
    /// The job handle (an address, so the tree is `Send` and `Sync`).
    job: usize,
}

impl Tree {
    pub(super) fn prepare(command: &mut Command) {
        command.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
    }

    pub(super) fn adopt(child: &Child) -> io::Result<Self> {
        Self::adopt_handle(child.as_raw_handle() as HANDLE, child.id())
    }

    pub(super) fn adopt_pid(pid: u32) -> io::Result<Self> {
        // SAFETY: a handle this function opens and closes.
        unsafe {
            let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE | PROCESS_SUSPEND_RESUME | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() {
                return Err(io::Error::last_os_error());
            }
            let tree = Self::adopt_handle(process, pid);
            CloseHandle(process);
            tree
        }
    }

    /// Puts `process` (created suspended) into a new job and resumes it.
    fn adopt_handle(process: HANDLE, pid: u32) -> io::Result<Self> {
        // SAFETY: plain Win32 calls on handles this function owns or
        // borrows from the caller, who keeps them open over the call.
        unsafe {
            let job = CreateJobObjectW(ptr::null(), ptr::null());
            if job.is_null() {
                return Err(io::Error::last_os_error());
            }
            // Closed (and the job emptied) if a step below fails.
            let tree = super::ProcessTree(Tree { job: job as usize });
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(job, JobObjectExtendedLimitInformation, (&raw const limits).cast(), mem::size_of_val(&limits) as u32)
                == 0
            {
                return Err(io::Error::last_os_error());
            }
            if AssignProcessToJobObject(job, process) == 0 {
                return Err(io::Error::last_os_error());
            }
            let status = NtResumeProcess(process);
            if status < 0 {
                return Err(io::Error::other(format!("could not resume process {pid} (status {status:#x})")));
            }
            let mut tree = mem::ManuallyDrop::new(tree);
            Ok(Tree { job: mem::take(&mut tree.0.job) })
        }
    }

    pub(super) fn kill(&self) {
        if self.job != 0 {
            // SAFETY: the job handle is open until `release`.
            unsafe {
                TerminateJobObject(self.handle(), 1);
            }
        }
    }

    /// The ids of the processes in the tree (console hosts included); when
    /// they can't be listed, how many there are.
    fn ids(&self) -> Result<Vec<u32>, usize> {
        #[repr(C)]
        struct List {
            head: JOBOBJECT_BASIC_PROCESS_ID_LIST,
            more: [usize; 255],
        }
        let mut list = List { head: JOBOBJECT_BASIC_PROCESS_ID_LIST::default(), more: [0; 255] };
        // SAFETY: `list` is a writable buffer of the size passed.
        let ok = unsafe {
            QueryInformationJobObject(
                self.handle(),
                JobObjectBasicProcessIdList,
                (&raw mut list).cast(),
                mem::size_of::<List>() as u32,
                ptr::null_mut(),
            )
        } != 0;
        if !ok {
            return Err(list.head.NumberOfAssignedProcesses as usize);
        }
        let listed = (list.head.NumberOfProcessIdsInList as usize).min(256);
        let ids = iter::once(list.head.ProcessIdList[0]).chain(list.more.iter().copied()).take(listed);
        Ok(ids.map(|pid| pid as u32).collect())
    }

    pub(super) fn live_count(&self) -> Option<usize> {
        match self.ids() {
            Ok(ids) => Some(ids.into_iter().filter(|&pid| !is_console_host(pid)).count()),
            Err(assigned) => (assigned > 0).then_some(assigned),
        }
    }

    /// From the job's list and accounting.
    pub(super) fn census(&self) -> Option<Census> {
        let spawned = self.spawned()?;
        let mut pids = self.ids().ok()?;
        pids.sort_unstable();
        Some(Census { pids, cpu: spawned.cpu, started: Some(spawned.count), stopped: false })
    }

    /// From the job's accounting.
    pub(super) fn spawned(&self) -> Option<Spawned> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: `info` is a writable buffer of the size passed.
        let ok = unsafe {
            QueryInformationJobObject(
                self.handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                mem::size_of_val(&info) as u32,
                ptr::null_mut(),
            )
        } != 0;
        // The times are in 100 ns units.
        let ticks = u64::try_from(info.TotalUserTime.saturating_add(info.TotalKernelTime)).unwrap_or(0);
        let cpu = std::time::Duration::from_nanos(ticks.saturating_mul(100));
        ok.then_some(Spawned { count: u64::from(info.TotalProcesses), cpu })
    }

    /// The job closes with dove, and closing it kills what is in it
    /// (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`).
    pub(super) fn kill_at_exit(&self) {}

    pub(super) fn release(&mut self) {
        if self.job != 0 {
            // SAFETY: closing the handle this tree owns, once.
            unsafe {
                CloseHandle(self.handle());
            }
            self.job = 0;
        }
    }

    fn handle(&self) -> HANDLE {
        self.job as HANDLE
    }
}

/// `pid`'s executable path; `None` when it can't be asked.
fn image_name(pid: u32) -> Option<String> {
    // SAFETY: a query-only process handle, closed here; the name buffer is
    // sized as passed.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut buffer = [0u16; 1024];
        let mut len = buffer.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buffer.as_mut_ptr(), &mut len) != 0;
        CloseHandle(process);
        ok.then(|| OsString::from_wide(&buffer[..len as usize]).to_string_lossy().into_owned())
    }
}

/// `conhost.exe`, which Windows starts for each console program and which
/// goes away with it.
fn is_console_host(pid: u32) -> bool {
    image_name(pid)
        .is_some_and(|path| path.rsplit(['\\', '/']).next().is_some_and(|name| name.eq_ignore_ascii_case("conhost.exe")))
}

/// A console program's output, without a console window.
fn quiet_output(program: &str, args: &[&str]) -> io::Result<String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub(super) fn kill_tree(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

pub(super) fn alive(pid: u32) -> bool {
    // SAFETY: querying and closing a handle this function opens.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            // Anything but "no such process" (say, access denied) means it exists.
            return GetLastError() != ERROR_INVALID_PARAMETER;
        }
        let mut code = 0u32;
        let queried = GetExitCodeProcess(handle, &mut code);
        CloseHandle(handle);
        queried == 0 || code == STILL_ACTIVE as u32
    }
}

pub(super) fn interrupt(pid: u32) -> crate::Result<()> {
    // The process runs in a console of its own (without a window): join it,
    // send Ctrl+C to everything in it but dove, and leave.
    // SAFETY: console calls; dove ignores Ctrl+C while attached.
    unsafe {
        if AttachConsole(pid) == 0 {
            // Already in a console (dove started from a terminal).
            FreeConsole();
            if AttachConsole(pid) == 0 {
                return Err(crate::Error::Io(io::Error::last_os_error()));
            }
        }
        SetConsoleCtrlHandler(None, 1);
        let sent = GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) != 0;
        let error = io::Error::last_os_error();
        FreeConsole();
        // The event is delivered on another thread: keep ignoring it until
        // it has been.
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(500));
            SetConsoleCtrlHandler(None, 0);
        });
        if sent { Ok(()) } else { Err(crate::Error::Io(error)) }
    }
}

pub(super) fn list() -> crate::Result<Vec<Process>> {
    Ok(super::parse_tasklist(&quiet_output("tasklist", &["/FO", "CSV", "/NH"])?))
}

pub(super) fn threads(pid: u32) -> Option<u32> {
    // SAFETY: the snapshot handle is checked before use and closed once; the
    // entry is a THREADENTRY32 of the size it says, which the calls write.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot.is_null() || snapshot == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut entry = THREADENTRY32 { dwSize: mem::size_of::<THREADENTRY32>() as u32, ..Default::default() };
        let mut count = 0;
        let mut more = Thread32First(snapshot, &mut entry) != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                count += 1;
            }
            more = Thread32Next(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
        (count > 0).then_some(count)
    }
}

pub(super) fn handles(pid: u32) -> Option<u32> {
    // SAFETY: the process handle is checked and closed; the count is
    // written into a local.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut count = 0u32;
        let read = GetProcessHandleCount(process, &mut count) != 0;
        CloseHandle(process);
        read.then_some(count)
    }
}

/// A console has no foreground process group to read.
pub(super) fn foreground(_pid: u32) -> Option<super::Foreground> {
    None
}

pub(super) fn listening_pid(port: u16) -> Option<u32> {
    // All protocols: `-p TCP` would leave out listeners on IPv6 only.
    super::netstat_listener(&quiet_output("netstat", &["-ano"]).ok()?, port)
}

/// When it was created (a FILETIME, in 100 ns ticks) and its program's
/// path.
pub(super) fn identity(pid: u32) -> Option<super::Identity> {
    use windows_sys::Win32::{Foundation::FILETIME, System::Threading::GetProcessTimes};
    let command = image_name(pid)?;
    // SAFETY: a query-only process handle, closed here; the times are plain
    // data written by the call.
    let created = unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        let ok = GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) != 0;
        CloseHandle(process);
        ok.then_some(created)?
    };
    let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    Some(super::Identity { started: ticks.to_string(), command })
}

/// Windows has no signals.
pub(super) fn signal(_status: ExitStatus) -> Option<i32> {
    None
}

pub(super) fn signal_name(_signal: i32) -> Option<&'static str> {
    None
}

pub(super) fn exit_status(code: i32) -> ExitStatus {
    ExitStatus::from_raw(code as u32)
}

pub(super) fn is_elevated() -> bool {
    // SAFETY: plain Win32 calls on a token this function opens and closes.
    unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut size = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&raw mut elevation).cast(),
            mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        );
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

pub(super) fn can_elevate() -> bool {
    // SAFETY: plain Win32 calls on a token this function opens and closes.
    unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut kind: TOKEN_ELEVATION_TYPE = 0;
        let mut size = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevationType,
            (&raw mut kind).cast(),
            mem::size_of::<TOKEN_ELEVATION_TYPE>() as u32,
            &mut size,
        );
        CloseHandle(token);
        ok != 0 && kind == TokenElevationTypeLimited
    }
}

fn wide(text: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain(iter::once(0)).collect()
}

pub(super) fn relaunch_elevated(args: &[OsString], refused: &str) -> crate::Result<()> {
    let exe = std::env::current_exe()?;
    let file = wide(&exe);
    let mut parameters = super::command_line(args);
    parameters.push(0);
    let directory = std::env::current_dir().ok().map(wide);
    let operation = wide("runas");
    // SAFETY: every pointer is a NUL-terminated UTF-16 string that outlives
    // the call (or null for the optional directory).
    let result = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            parameters.as_ptr(),
            directory.as_ref().map_or(ptr::null(), |directory| directory.as_ptr()),
            SW_SHOWNORMAL,
        )
    };
    // Above 32 is success: the elevated copy takes over.
    if result as isize > 32 {
        return Ok(());
    }
    let text = wide(refused);
    let caption = wide("dove");
    // SAFETY: NUL-terminated strings that outlive the call; no owner window.
    unsafe { MessageBoxW(ptr::null_mut(), text.as_ptr(), caption.as_ptr(), MB_OK | MB_ICONWARNING) };
    Err(crate::Error::Os(format!("the elevated start was refused (ShellExecute {})", result as isize)))
}

pub(super) fn silence_error_boxes() {
    // SAFETY: both calls only read and write the process's error mode.
    unsafe { SetErrorMode(GetErrorMode() | SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX) };
}

pub(super) fn let_children_take_ctrl_c() {
    // A null handler with FALSE clears the process's "ignore Ctrl+C" flag,
    // which CREATE_NEW_PROCESS_GROUP set and children inherit. It needs no
    // console.
    // SAFETY: only changes this process's Ctrl+C flag.
    unsafe { SetConsoleCtrlHandler(None, 0) };
}

pub(super) fn attach_parent_console() {
    // Null without a console, INVALID_HANDLE_VALUE on an error.
    let absent = |handle: HANDLE| handle.is_null() || handle == INVALID_HANDLE_VALUE;
    // SAFETY: the three take and return plain values, and a handle put back
    // is one this process already held.
    unsafe {
        let (out, err) = (GetStdHandle(STD_OUTPUT_HANDLE), GetStdHandle(STD_ERROR_HANDLE));
        if (absent(out) || absent(err)) && AttachConsole(ATTACH_PARENT_PROCESS) != 0 {
            // Attaching points every standard handle at the console: a
            // redirected one goes back.
            if !absent(out) {
                SetStdHandle(STD_OUTPUT_HANDLE, out);
            }
            if !absent(err) {
                SetStdHandle(STD_ERROR_HANDLE, err);
            }
        }
    }
}

const UTF8: u32 = 65001;

pub(super) fn console_decode(bytes: &[u8]) -> Option<String> {
    // SAFETY: argument-less queries.
    let (console, ansi) = unsafe {
        let console = GetConsoleOutputCP();
        (if console == 0 { GetOEMCP() } else { console }, GetACP())
    };
    [console, ansi].into_iter().filter(|&page| page != UTF8).find_map(|page| decode_code_page(page, bytes))
}

/// `bytes` decoded with Windows code page `page`; `None` when they are not
/// valid in it.
fn decode_code_page(page: u32, bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return Some(String::new());
    }
    let len = i32::try_from(bytes.len()).ok()?;
    // SAFETY: lengths match the buffers; the first call only measures.
    unsafe {
        let needed = MultiByteToWideChar(page, MB_ERR_INVALID_CHARS, bytes.as_ptr(), len, ptr::null_mut(), 0);
        if needed <= 0 {
            return None;
        }
        let mut wide = vec![0u16; needed as usize];
        let written = MultiByteToWideChar(page, MB_ERR_INVALID_CHARS, bytes.as_ptr(), len, wide.as_mut_ptr(), needed);
        if written <= 0 {
            return None;
        }
        wide.truncate(written as usize);
        Some(String::from_utf16_lossy(&wide))
    }
}

#[cfg(test)]
mod tests {
    use std::process::Output;

    use windows_sys::Win32::System::Threading::CREATE_DEFAULT_ERROR_MODE;

    use super::*;

    #[test]
    fn legacy_code_pages_decode_cleanly_or_not_at_all() {
        assert_eq!(decode_code_page(1252, b"caf\xE9").as_deref(), Some("café"));
        assert_eq!(decode_code_page(850, b"\x82t\x82").as_deref(), Some("été"));
        assert_eq!(decode_code_page(932, b"\x81"), None);
    }

    /// Which process of the error-mode test this one is.
    const ROLE: &str = "DOVE_ERROR_BOXES_ROLE";

    /// The error-mode test again, as `role`.
    fn again(role: &str, flags: u32) -> Output {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "process::windows::tests::a_program_dove_starts_shows_no_system_error_box", "--nocapture"])
            .env(ROLE, role)
            .creation_flags(flags)
            .output()
            .unwrap()
    }

    /// It is the program that fails to load whose mode decides whether a
    /// box shows. The test runs itself as dove started the way Explorer
    /// starts it (Windows' default mode, whatever mode the tests run in),
    /// which starts itself once more as the program and passes on the mode
    /// that one was given.
    #[test]
    fn a_program_dove_starts_shows_no_system_error_box() {
        match std::env::var(ROLE).as_deref() {
            Ok("program") => {
                // SAFETY: reads this process's error mode.
                println!("mode={}", unsafe { GetErrorMode() });
                return;
            }
            Ok("dove") => {
                crate::process::silence_error_boxes();
                print!("{}", String::from_utf8_lossy(&again("program", 0).stdout));
                return;
            }
            _ => {}
        }
        let output = again("dove", CREATE_DEFAULT_ERROR_MODE);
        let text = String::from_utf8_lossy(&output.stdout);
        // With one test thread the line starts with the test's name.
        let mode: u32 = text
            .lines()
            .find_map(|line| line.split_once("mode="))
            .unwrap_or_else(|| panic!("the program printed no mode: {text}"))
            .1
            .trim()
            .parse()
            .unwrap();
        let quiet = SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX;
        assert_eq!(mode & quiet, quiet, "the program's error mode is {mode:#x}");
    }
}
