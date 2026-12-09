//! [`Program`]: the project's own program run from the Run view (Run, or
//! Ctrl+F5) without the debugger: built first by the app's build runner,
//! then started with its output read as a log ([`super::log`]), a line of
//! input to send it, what it uses ([`super::stats`]) and how it ended
//! (stopped, exited, or crashed with a panic).

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    io::{self, PipeReader, Read, Write as _},
    path::{Path, PathBuf},
    process::{ChildStdin, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use dove_build::RunCommand;
use dove_dap::LaunchConfig;
use dove_os::process::{Ended, ProcessTree};
use gpui_kit::*;

use super::{
    log::{self, LogLine, Panic},
    stats::{History, Sampler},
};
use crate::panes::build::{self, BuildsEvent};

/// Lines of output kept; older ones are dropped.
const MAX_LINES: usize = 20_000;
/// Raw lines kept to find a panic in once it crashed.
const PANIC_TAIL: usize = 200;
/// How often what the program uses is read.
const SAMPLE_EVERY: Duration = Duration::from_secs(1);
/// The most output read from a pipe at once.
const CHUNK: usize = 8 * 1024;
/// Chunks of output waiting for the window: a program writing faster
/// waits on its pipe, so a flood can't pile up in memory.
pub(super) const BACKLOG: usize = 64;
/// Chunks shown at once; with more waiting, the window draws a frame (and
/// takes a click on Stop) before the next ones.
pub(super) const BATCH: usize = 16;
/// The pause between batches while output waits.
pub(super) const BATCH_PAUSE: Duration = Duration::from_millis(8);
/// A line without a newline ends at this many bytes.
pub(super) const MAX_LINE: usize = 16 * 1024;

/// A CMake project never configured: Run builds it first (which configures
/// it), then reads what it runs and starts that, as Debug does.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Configuring {
    /// Its build runs.
    Building,
    /// Built: its targets are being read again (the build runner's
    /// generation was this when the build ended).
    Reading { generation: u64 },
}

/// Where the program is.
#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    Idle,
    /// The build runner builds it (run `run`).
    Building { run: u64 },
    /// The build failed (run `run`), so it never started.
    BuildFailed { run: u64 },
    /// It could not start: nothing to run, or the program would not launch.
    Failed { message: SharedString },
    Running { pid: u32, started: Instant },
    /// It ended: `stopped` by the user, else on its own, as `ended` says;
    /// `panic` when its output says it panicked.
    Ended {
        pid: u32,
        ended: Ended,
        after: Duration,
        stopped: bool,
        panic: Option<Panic>,
    },
}

impl Phase {
    pub fn is_running(&self) -> bool {
        matches!(self, Phase::Running { .. })
    }

    /// It ended on its own with a failure: a panic, a non-zero code, a
    /// signal (Unix) or a crash status (Windows).
    pub fn crashed(&self) -> bool {
        matches!(self, Phase::Ended { stopped: false, ended, panic, .. } if panic.is_some() || failed(*ended))
    }
}

/// Whether a program that ended on its own as `ended` failed: a non-zero
/// code, a signal (a segfault, `abort()`, an out-of-memory kill) or a
/// Windows crash status.
fn failed(ended: Ended) -> bool {
    match ended {
        Ended::Success | Ended::Unknown => false,
        Ended::Code(code) => code != 0,
        Ended::Signal { .. } | Ended::Crash { .. } => true,
    }
}

/// How a program ended, in words for "crashed after 3 s (…)": "exit code
/// 101", "signal SIGSEGV", "status 0xC0000005 (access violation)"; `None`
/// for a clean exit or one that can't be told.
pub fn ended_words(ended: Ended) -> Option<String> {
    Some(match ended {
        Ended::Success | Ended::Unknown => return None,
        Ended::Code(code) => format!("exit code {code}"),
        Ended::Signal { name: Some(name), .. } => format!("signal {name}"),
        Ended::Signal { number, name: None } => format!("signal {number}"),
        Ended::Crash { status, name: Some(name) } => format!("status 0x{status:08X} ({name})"),
        Ended::Crash { status, name: None } => format!("status 0x{status:08X}"),
    })
}

pub struct Program {
    root: Option<PathBuf>,
    /// The project's toolchain's Rust sources, when rust-src is installed:
    /// where a backtrace's `/rustc/<commit>/library/…` places are.
    rust_src: Option<PathBuf>,
    /// A program of launch.json it runs instead of Run's target.
    config: Option<LaunchConfig>,
    /// How to start Run's target once built, read when its build started
    /// (the build runner's targets follow the project shown).
    command: Option<RunCommand>,
    /// Building a CMake project never configured, to read what it runs.
    configuring: Option<Configuring>,
    /// "dove · debug build": the target and its configuration.
    label: SharedString,
    phase: Phase,
    lines: VecDeque<LogLine>,
    /// Lines as they came, for finding a panic.
    raw_tail: VecDeque<String>,
    /// The last line, as it came, while it hasn't ended (a prompt waiting
    /// for input): the next output carries on with it.
    open: Option<String>,
    warnings: usize,
    errors: usize,
    /// Lines for its stdin, written on a thread of their own.
    stdin: Option<mpsc::Sender<String>>,
    stop: Option<Arc<AtomicBool>>,
    pub history: History,
    _builds: [Subscription; 2],
    tasks: Vec<Task<()>>,
}

#[derive(Default)]
struct ProgramGlobal(HashMap<PathBuf, Entity<Program>>);

impl Global for ProgramGlobal {}

/// The program runner of the project in `root` (created on first use):
/// each project runs its own program.
pub fn program(root: &Path, cx: &mut App) -> Entity<Program> {
    if let Some(program) = cx.default_global::<ProgramGlobal>().0.get(root) {
        return program.clone();
    }
    let program = cx.new(|cx| {
        let builds = build::builds(cx);
        let finished = cx.subscribe(&builds, |this: &mut Program, _, event: &BuildsEvent, cx| {
            let BuildsEvent::Finished { run, success, .. } = *event;
            this.build_finished(run, success, cx);
        });
        let replaced = cx.observe(&builds, |this: &mut Program, _, cx| this.builds_changed(cx));
        Program {
            root: None,
            rust_src: None,
            config: None,
            command: None,
            configuring: None,
            label: SharedString::default(),
            phase: Phase::Idle,
            lines: VecDeque::new(),
            raw_tail: VecDeque::new(),
            open: None,
            warnings: 0,
            errors: 0,
            stdin: None,
            stop: None,
            history: History::default(),
            _builds: [finished, replaced],
            tasks: Vec::new(),
        }
    });
    cx.global_mut::<ProgramGlobal>().0.insert(root.to_path_buf(), program.clone());
    program
}

/// "dove · debug build" from Run's target and configuration.
pub fn run_label(cx: &App) -> Option<SharedString> {
    let labels = build::run_labels(cx)?;
    Some(match &labels.config {
        Some(config) => format!("{} · {} build", labels.target, config.to_lowercase()).into(),
        None => labels.target.clone(),
    })
}

/// A debug session's title: its program's name ("dirsize"), as Run's label
/// ("dirsize · debug build") while that program is Run's target. Run's
/// target follows the project shown, so a session of another project keeps
/// its own name.
pub fn session_title(program: &str, run_label: Option<&str>) -> SharedString {
    match run_label {
        Some(label) if label.split(" · ").next() == Some(program) => SharedString::from(label.to_owned()),
        _ => SharedString::from(program.to_owned()),
    }
}

impl Program {
    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    pub fn label(&self) -> &SharedString {
        &self.label
    }

    pub fn lines(&self) -> &VecDeque<LogLine> {
        &self.lines
    }

    pub fn warnings(&self) -> usize {
        self.warnings
    }

    pub fn errors(&self) -> usize {
        self.errors
    }

    pub fn pid(&self) -> Option<u32> {
        match self.phase {
            Phase::Running { pid, .. } => Some(pid),
            _ => None,
        }
    }

    /// Something to show: it builds, runs, or ran.
    pub fn is_active(&self) -> bool {
        !matches!(self.phase, Phase::Idle)
    }

    /// Build Run's target, then run it, stopping the one that runs.
    pub fn start(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        self.config = None;
        self.begin(root, true, cx);
    }

    /// Build the project, then run `config` (a program of launch.json, run
    /// without the debugger), stopping the one that runs.
    pub fn start_config(&mut self, root: PathBuf, config: LaunchConfig, cx: &mut Context<Self>) {
        self.config = Some(config);
        self.begin(root, true, cx);
    }

    /// `configure`: a CMake project never configured is built first, and
    /// what it runs is read after.
    fn begin(&mut self, root: PathBuf, configure: bool, cx: &mut Context<Self>) {
        self.stop_process();
        self.configuring = None;
        self.label = match &self.config {
            Some(config) => config.name.clone().into(),
            None => run_label(cx).unwrap_or_else(|| SharedString::new_static("Run")),
        };
        if self.root.as_ref() != Some(&root) {
            self.rust_src = None;
            let dir = root.clone();
            cx.spawn(async move |this, cx| {
                let found = cx.background_executor().spawn({
                    let dir = dir.clone();
                    async move { rust_src(&dir) }
                });
                let found = found.await;
                let _ = this.update(cx, |this, cx| {
                    if this.root.as_ref() == Some(&dir) {
                        this.rust_src = found;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        self.root = Some(root.clone());
        self.command = None;
        let built = match self.config {
            Some(_) => build::build_project(root, cx),
            // Nothing to run until a build configures it: build it first,
            // then read what it starts (in `builds_changed`).
            None if configure && build::unconfigured(&root, cx) => {
                self.configuring = Some(Configuring::Building);
                build::build_project(root, cx)
            }
            // What it starts is read now, while the targets are this project's.
            None => build::build_for_run(root, cx).and_then(|run| {
                self.command = Some(build::run_command(cx)?);
                Ok(Some(run))
            }),
        };
        match built {
            Ok(Some(run)) => self.phase = Phase::Building { run },
            // Nothing to build first.
            Ok(None) => self.launch_next(cx),
            Err(message) => self.phase = Phase::Failed { message: message.into() },
        }
        cx.notify();
    }

    /// Stop it and start it again (building first).
    pub fn restart(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.root.clone() else { return };
        self.begin(root, true, cx);
    }

    /// Stop the build for it, or the program.
    pub fn stop(&mut self, cx: &mut Context<Self>) {
        match self.phase {
            Phase::Building { run } => {
                // Only its own build: another may have taken its place.
                if build::running_id(cx) == Some(run) {
                    build::stop(cx);
                }
                self.phase = Phase::Idle;
                self.configuring = None;
            }
            Phase::Running { .. } => self.stop_process(),
            _ => return,
        }
        cx.notify();
    }

    fn stop_process(&mut self) {
        if let Phase::Running { pid, .. } = self.phase
            && let Some(stop) = &self.stop
        {
            stop.store(true, Ordering::SeqCst);
            let _ = std::thread::Builder::new()
                .name("dove-run-stop".into())
                .spawn(move || dove_os::process::kill_tree(pid));
        }
    }

    /// Send a line to its stdin (written on a thread of its own: a program
    /// that reads nothing never holds the window up).
    pub fn send_input(&mut self, text: &str) -> Result<(), String> {
        let stdin = self.stdin.as_ref().ok_or("The program isn't running")?;
        stdin.send(format!("{text}\n")).map_err(|_| "The program no longer reads its input".to_owned())
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.lines.clear();
        self.open = None;
        self.warnings = 0;
        self.errors = 0;
        cx.notify();
    }

    /// The build runner changed: a configuring build's targets were read
    /// (start it now, with what it runs), or its build will never finish.
    fn builds_changed(&mut self, cx: &mut Context<Self>) {
        let Phase::Building { run } = self.phase else { return };
        if let Some(Configuring::Reading { generation }) = self.configuring {
            if build::run_generation(cx) != generation
                && build::targets_read(cx)
                && let Some(root) = self.root.clone()
            {
                self.begin(root, false, cx);
            }
            return;
        }
        // Another build (a task, Build on save, an agent's, the
        // debugger's) replaced it, or someone stopped it.
        if let Some(message) = build::replaced(run, cx) {
            self.phase = Phase::Failed { message: message.into() };
            cx.notify();
        }
    }

    fn build_finished(&mut self, run: u64, success: bool, cx: &mut Context<Self>) {
        if self.phase != (Phase::Building { run }) {
            return;
        }
        if !success {
            self.phase = Phase::BuildFailed { run };
            self.configuring = None;
            cx.notify();
            return;
        }
        if self.configuring == Some(Configuring::Building) {
            // The build runner reads the targets again now.
            self.configuring = Some(Configuring::Reading { generation: build::run_generation(cx) });
            return;
        }
        self.launch_next(cx);
    }

    /// Start what was built: the configuration, else Run's target.
    fn launch_next(&mut self, cx: &mut Context<Self>) {
        let command = match &self.config {
            Some(config) => match &config.program {
                Some(program) => {
                    let (program, args) = without_debugger(config.adapter, program, &config.args);
                    let cwd = config.cwd.clone().or_else(|| self.root.clone()).unwrap_or_default();
                    Ok((RunCommand { program, args, cwd }, config.env.clone()))
                }
                None => Err(format!("{} names no program to run", config.name)),
            },
            None => self.command.clone().ok_or_else(|| "Nothing was read to run".to_owned()).map(|command| (command, BTreeMap::new())),
        };
        match command {
            Ok((command, env)) => self.launch(command, env, cx),
            Err(message) => {
                self.phase = Phase::Failed { message: message.into() };
                cx.notify();
            }
        }
    }

    fn launch(&mut self, run: RunCommand, env: BTreeMap<String, String>, cx: &mut Context<Self>) {
        let mut command = Command::new(&run.program);
        // Python buffers its output on a pipe: lines would show only once
        // it ended or wrote 8 KB.
        command.args(&run.args).current_dir(&run.cwd).env("PYTHONUNBUFFERED", "1").envs(env).stdin(Stdio::piped());
        // A tree of its own: Stop reaches what it starts, and it all ends
        // when dove quits.
        ProcessTree::prepare(&mut command);
        let spawned = output_pipe(&mut command).and_then(|output| Ok((command.spawn()?, output)));
        // The pipe's writing ends go with it: reading ends when the program does.
        drop(command);
        let spawned = spawned.and_then(|(mut child, output)| match ProcessTree::adopt(&child) {
            Ok(tree) => Ok((child, tree, output)),
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(err)
            }
        });
        let (mut child, tree, output) = match spawned {
            Ok(spawned) => spawned,
            Err(err) => {
                self.phase = Phase::Failed {
                    message: format!("Could not start {}: {err}", run.program.display()).into(),
                };
                cx.notify();
                return;
            }
        };
        let pid = child.id();
        let started = Instant::now();
        self.lines.clear();
        self.raw_tail.clear();
        self.open = None;
        self.warnings = 0;
        self.errors = 0;
        self.history.clear();
        self.phase = Phase::Running { pid, started };
        self.stdin = child.stdin.take().map(stdin_writer);
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = Some(stop.clone());

        let (chunks, received) = smol::channel::bounded::<String>(BACKLOG);
        let _ = read_chunks(output, move |text| chunks.send_blocking(text).is_ok());
        let (exit_sender, exited) = smol::channel::bounded::<Ended>(1);
        tree.kill_at_exit();
        let _ = std::thread::Builder::new().name("dove-run-wait".into()).spawn(move || {
            let ended = child.wait().map_or(Ended::Unknown, dove_os::process::ended);
            // What it left running in its tree goes with it.
            drop(tree);
            let _ = exit_sender.send_blocking(ended);
        });

        // Output, in batches with a frame between them while more waits.
        let output = cx.spawn(async move |this, cx| {
            while let Ok(first) = received.recv().await {
                let mut batch = vec![first];
                while batch.len() < BATCH
                    && let Ok(next) = received.try_recv()
                {
                    batch.push(next);
                }
                let more = batch.len() == BATCH;
                if this.update(cx, |this, cx| this.push_output(batch, cx)).is_err() {
                    return;
                }
                if more {
                    cx.background_executor().timer(BATCH_PAUSE).await;
                }
            }
            // Both pipes closed: the program (and what held them) ended.
            let ended = exited.recv().await.unwrap_or(Ended::Unknown);
            let _ = this.update(cx, |this, cx| this.ended(pid, ended, started, cx));
        });
        let sampler = Arc::new(Sampler::new(pid));
        let sampling = cx.spawn(async move |this, cx| {
            loop {
                let sampler = sampler.clone();
                let reading = cx.background_executor().spawn(async move { sampler.read() }).await;
                let Some(reading) = reading else { return };
                let running = this
                    .update(cx, |this, cx| {
                        let running = this.pid() == Some(pid);
                        if running {
                            this.history.push(reading);
                            cx.notify();
                        }
                        running
                    })
                    .unwrap_or(false);
                if !running {
                    return;
                }
                cx.background_executor().timer(SAMPLE_EVERY).await;
            }
        });
        self.tasks = vec![output, sampling];
        cx.notify();
    }

    fn push_output(&mut self, batch: Vec<String>, cx: &mut Context<Self>) {
        let now = chrono::Local::now().format("%H:%M:%S%.3f").to_string();
        for chunk in batch {
            let open = self.open.take();
            if open.is_some() {
                self.pop_line();
            }
            for (raw, ended) in split_output(open.as_deref().unwrap_or_default(), &chunk) {
                self.push_line(&raw, &now);
                if !ended {
                    self.open = Some(raw);
                }
            }
        }
        cx.notify();
    }

    fn push_line(&mut self, raw: &str, now: &str) {
        let text = dove_build::ansi::strip(raw.trim_end_matches('\r')).into_owned();
        let line = log::parse(&text, now, false);
        if line.is_warning() {
            self.warnings += 1;
        } else if line.is_error() {
            self.errors += 1;
        }
        if self.lines.len() == MAX_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
        if self.raw_tail.len() == PANIC_TAIL {
            self.raw_tail.pop_front();
        }
        self.raw_tail.push_back(text);
    }

    /// Take back the last line (one that hadn't ended, to show it longer).
    fn pop_line(&mut self) {
        if let Some(line) = self.lines.pop_back() {
            if line.is_warning() {
                self.warnings = self.warnings.saturating_sub(1);
            } else if line.is_error() {
                self.errors = self.errors.saturating_sub(1);
            }
        }
        self.raw_tail.pop_back();
    }

    fn ended(&mut self, pid: u32, ended: Ended, started: Instant, cx: &mut Context<Self>) {
        if self.pid() != Some(pid) {
            return;
        }
        let stopped = self.stop.as_ref().is_some_and(|stop| stop.load(Ordering::SeqCst));
        let panic = (!stopped).then(|| log::last_panic(self.raw_tail.iter().map(String::as_str))).flatten();
        self.phase = Phase::Ended {
            pid,
            ended,
            after: started.elapsed(),
            stopped,
            panic,
        };
        self.stdin = None;
        self.stop = None;
        cx.notify();
    }

    /// Where a place the output names is on this computer: against the
    /// project when relative (the output names it relative to where cargo
    /// ran), in the toolchain's Rust sources when it is in Rust's own
    /// library (`/rustc/<commit>/library/…`). `None` for those without
    /// rust-src.
    pub fn resolve(&self, path: &Path) -> Option<PathBuf> {
        if let Some(part) = log::rust_library_part(path) {
            return self.rust_src.as_ref().map(|src| src.join(part));
        }
        Some(match &self.root {
            Some(root) if path.is_relative() => root.join(path),
            _ => path.to_path_buf(),
        })
    }
}

/// How a launch.json `program` runs without its debugger: what lldb runs,
/// a .NET program with an apphost and a built Go binary as they are; a
/// Python script with Python, a JavaScript file with Node, a .NET assembly
/// with `dotnet`, a Go package with `go run`.
fn without_debugger(adapter: dove_dap::AdapterId, program: &Path, args: &[String]) -> (PathBuf, Vec<String>) {
    use dove_dap::AdapterId;
    let (runner, before): (&str, &[&str]) = match adapter {
        AdapterId::Debugpy => (if cfg!(windows) { "python" } else { "python3" }, &[]),
        AdapterId::JsDebug => ("node", &[]),
        AdapterId::Netcoredbg if program.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("dll")) => ("dotnet", &[]),
        AdapterId::Delve if program.is_dir() => ("go", &["run"]),
        AdapterId::LldbDap | AdapterId::CodeLldb | AdapterId::Netcoredbg | AdapterId::Delve => return (program.to_path_buf(), args.to_vec()),
    };
    let mut all: Vec<String> = before.iter().map(|word| (*word).to_owned()).collect();
    all.push(program.to_string_lossy().into_owned());
    all.extend(args.iter().cloned());
    (PathBuf::from(runner), all)
}

/// The Rust sources of the toolchain `root` builds with
/// (`<sysroot>/lib/rustlib/src/rust`), when rustup's rust-src is installed.
/// Blocking: asks rustc.
fn rust_src(root: &Path) -> Option<PathBuf> {
    let mut command = Command::new(dove_os::paths::find_program("rustc")?);
    command.args(["--print", "sysroot"]).current_dir(root).stdin(Stdio::null());
    let output = dove_os::spawn::quiet(&mut command).output().ok().filter(|output| output.status.success())?;
    let src = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()).join("lib").join("rustlib").join("src").join("rust");
    src.join("library").is_dir().then_some(src)
}

/// Send `command`'s stdout and stderr down one pipe, as a terminal gets
/// them, and return its reading end: lines then come in the order they were
/// written (two pipes read on two threads come in whichever order the
/// threads run, so a program's stderr could show before the stdout it
/// wrote first).
pub(super) fn output_pipe(command: &mut Command) -> io::Result<PipeReader> {
    let (reader, writer) = io::pipe()?;
    command.stdout(writer.try_clone()?).stderr(writer);
    Ok(reader)
}

/// Output as text: UTF-8, else (on Windows) the console's code page a
/// native program writes in, else UTF-8 with replacement characters.
fn output_text(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.into(),
        Err(_) => dove_os::process::console_decode(bytes).map_or_else(|| String::from_utf8_lossy(bytes), Into::into),
    }
}

/// Read `pipe` on a thread of its own, handing `send` what comes as it
/// comes, so a prompt without a newline shows at once: chunks of at most
/// [`CHUNK`] bytes, cut after a whole character. Ends with the pipe, or
/// once `send` says no.
pub(super) fn read_chunks(mut pipe: impl Read + Send + 'static, mut send: impl FnMut(String) -> bool + Send + 'static) -> io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("dove-run-output".into()).spawn(move || {
        let mut buffer = vec![0; CHUNK];
        let mut kept = 0;
        loop {
            let read = match pipe.read(&mut buffer[kept..]) {
                Ok(0) => break,
                Ok(read) => read,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let filled = kept + read;
            let whole = complete_utf8(&buffer[..filled]);
            let text = output_text(&buffer[..whole]).into_owned();
            buffer.copy_within(whole..filled, 0);
            kept = filled - whole;
            if !text.is_empty() && !send(text) {
                return;
            }
        }
        if kept > 0 {
            send(String::from_utf8_lossy(&buffer[..kept]).into_owned());
        }
    })
}

/// How much of `bytes` ends after a whole character: all but a UTF-8
/// sequence cut short at its end (the next read finishes it).
fn complete_utf8(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Err(err) if err.error_len().is_none() => err.valid_up_to(),
        _ => bytes.len(),
    }
}

/// Output `text`, a chunk that may end mid-line, after `open` (the last
/// line so far, when it hadn't ended): the lines it makes, each with
/// whether it ended. A carriage return redraws its line (what follows it
/// is the line); a line reaching [`MAX_LINE`] bytes ends there.
fn split_output(open: &str, text: &str) -> Vec<(String, bool)> {
    let mut lines = Vec::new();
    let mut line = open.to_owned();
    let mut segments = text.split('\n').peekable();
    while let Some(segment) = segments.next() {
        line.push_str(segment);
        // Keep what follows the last `\r` but one that ends it (a `\r\n`, or
        // a redraw whose text comes next).
        let body = line.strip_suffix('\r').unwrap_or(&line);
        if let Some(at) = body.rfind('\r') {
            line.drain(..=at);
        }
        let ended = segments.peek().is_some() || line.len() >= MAX_LINE;
        if ended || !line.is_empty() {
            lines.push((std::mem::take(&mut line), ended));
        }
    }
    lines
}

/// A thread writing the lines it is sent to `stdin`, until one can't be
/// written (the program ended) or the sender goes.
fn stdin_writer(mut stdin: ChildStdin) -> mpsc::Sender<String> {
    let (sender, received) = mpsc::channel::<String>();
    let _ = std::thread::Builder::new().name("dove-run-input".into()).spawn(move || {
        for text in received {
            if stdin.write_all(text.as_bytes()).and_then(|()| stdin.flush()).is_err() {
                return;
            }
        }
    });
    sender
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::rust_2024::test;

    fn ended(ended: Ended, stopped: bool) -> Phase {
        Phase::Ended {
            pid: 1,
            ended,
            after: Duration::from_secs(3),
            stopped,
            panic: None,
        }
    }

    #[test]
    fn a_signal_or_a_crash_status_is_a_crash_unless_the_user_stopped_it() {
        let abort = Ended::Signal { number: 6, name: Some("SIGABRT") };
        assert!(ended(abort, false).crashed(), "abort() on Unix");
        assert!(!ended(abort, true).crashed(), "Stop's own signal");
        assert!(ended(Ended::Crash { status: 0xC000_0005, name: Some("access violation") }, false).crashed());
        assert!(ended(Ended::Code(101), false).crashed());
        assert!(!ended(Ended::Code(0), false).crashed());
        assert!(!ended(Ended::Success, false).crashed());
        assert!(!ended(Ended::Unknown, false).crashed());
    }

    #[test]
    fn how_it_ended_reads_as_a_code_a_signal_or_a_status() {
        assert_eq!(ended_words(Ended::Code(101)).as_deref(), Some("exit code 101"));
        assert_eq!(ended_words(Ended::Signal { number: 11, name: Some("SIGSEGV") }).as_deref(), Some("signal SIGSEGV"));
        assert_eq!(ended_words(Ended::Signal { number: 42, name: None }).as_deref(), Some("signal 42"));
        assert_eq!(
            ended_words(Ended::Crash { status: 0xC000_0005, name: Some("access violation") }).as_deref(),
            Some("status 0xC0000005 (access violation)")
        );
        assert_eq!(ended_words(Ended::Success), None);
    }

    /// The real thing: a program that aborts ends with SIGABRT, a crash.
    #[cfg(unix)]
    #[test]
    fn an_aborted_program_reads_as_a_crash() {
        let status = Command::new("sh").args(["-c", "kill -ABRT $$"]).status().expect("sh runs");
        let how = dove_os::process::ended(status);
        assert!(matches!(how, Ended::Signal { name: Some("SIGABRT"), .. }), "{how:?}");
        assert!(ended(how, false).crashed());
    }

    #[test]
    fn each_project_runs_its_own_program() {
        let cx = gpui_test::TestAppContext::single();
        cx.update(|cx| {
            let a = program(Path::new("/p/a"), cx);
            let b = program(Path::new("/p/b"), cx);
            assert_ne!(a.entity_id(), b.entity_id());
            assert_eq!(program(Path::new("/p/a"), cx).entity_id(), a.entity_id(), "the same project, the same runner");
        });
    }

    #[test]
    fn a_prompt_without_a_newline_shows_and_carries_on() {
        assert_eq!(split_output("", "Name: "), [("Name: ".to_owned(), false)]);
        // The answer echoes after it: the same line, now ended.
        assert_eq!(split_output("Name: ", "Hi\nnext"), [("Name: Hi".to_owned(), true), ("next".to_owned(), false)]);
        assert_eq!(split_output("", "a\r\n\n"), [("a\r".to_owned(), true), (String::new(), true)]);
        // A progress line redraws itself.
        assert_eq!(split_output("", "50%\r"), [("50%\r".to_owned(), false)]);
        assert_eq!(split_output("50%\r", "60%"), [("60%".to_owned(), false)]);
    }

    #[test]
    fn a_line_that_never_ends_is_cut() {
        let flood = "x".repeat(CHUNK);
        let mut open = String::new();
        let mut lines = 0;
        for _ in 0..10 {
            for (line, ended) in split_output(&open, &flood) {
                assert!(line.len() < MAX_LINE + CHUNK, "{}", line.len());
                open = if ended { lines += 1; String::new() } else { line };
            }
        }
        assert!(lines >= 4, "{lines}");
    }

    #[test]
    fn a_character_cut_by_a_read_waits_for_the_rest() {
        let text = "héllo".as_bytes();
        assert_eq!(complete_utf8(&text[..2]), 1, "the first byte of é");
        assert_eq!(complete_utf8(text), text.len());
        assert_eq!(complete_utf8(b"\xff ok"), 4, "bad bytes are not waited for");
    }

    /// The reader hands on a prompt at once and blocks the program, not
    /// dove, once the window is behind.
    #[test]
    fn output_is_read_as_it_comes_with_a_bounded_backlog() {
        let (reader, mut writer) = io::pipe().unwrap();
        let (sender, received) = smol::channel::bounded::<String>(2);
        let thread = read_chunks(reader, move |text| sender.send_blocking(text).is_ok()).unwrap();
        writer.write_all(b"Name: ").unwrap();
        assert_eq!(received.recv_blocking().unwrap(), "Name: ");
        let writing = std::thread::spawn(move || {
            for _ in 0..16 {
                writer.write_all(&[b'y'; CHUNK]).unwrap();
            }
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(received.len() <= 2, "the backlog stays bounded");
        let mut total = 0;
        while let Ok(text) = received.recv_blocking() {
            total += text.len();
        }
        writing.join().unwrap();
        thread.join().unwrap();
        assert_eq!(total, 16 * CHUNK);
    }

    #[test]
    fn a_launch_program_runs_with_its_interpreter() {
        use dove_dap::AdapterId;
        let args = ["--port".to_owned(), "8000".to_owned()];
        let (program, all) = without_debugger(AdapterId::Debugpy, Path::new("/p/app.py"), &args);
        assert_eq!(program, PathBuf::from(if cfg!(windows) { "python" } else { "python3" }));
        assert_eq!(all, ["/p/app.py", "--port", "8000"]);
        assert_eq!(without_debugger(AdapterId::JsDebug, Path::new("/p/server.js"), &[]).0, PathBuf::from("node"));
        assert_eq!(without_debugger(AdapterId::Netcoredbg, Path::new("/p/bin/App.dll"), &[]).0, PathBuf::from("dotnet"));
        assert_eq!(without_debugger(AdapterId::LldbDap, Path::new("/p/target/debug/app"), &args), (PathBuf::from("/p/target/debug/app"), args.to_vec()));
    }

    #[test]
    fn output_that_is_not_utf8_is_read_in_the_consoles_code_page() {
        assert_eq!(output_text("café\n".as_bytes()), "café\n");
        // Windows reads it in the console's code page; elsewhere output is
        // UTF-8 or nothing in particular.
        assert_eq!(output_text(b"caf\xE9").contains('\u{FFFD}'), !cfg!(windows));
    }
}
