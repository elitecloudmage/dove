//! The build pane, and [`Builds`], the app's one build runner: Build, Check
//! and Test for whatever build system the folder uses (see `dove_build`),
//! streamed into a log with the tools' colours, with progress and timing in
//! the header. Diagnostics go to the problem store ([`super::problems`]).
//!
//! [`Builds`] also knows what the project can run (its executable targets,
//! configurations and toolchain, for the top strip's run configuration pill
//! and Run), and which of them is selected, kept per project in the
//! settings.

use std::{
    cell::Cell,
    collections::VecDeque,
    f32::consts::FRAC_PI_2,
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use dove_build::{
    BuildEvent, BuildHandle, Job, Project, RootTrimmer, RunCommand, RunOptions, Scope, Selection, ansi,
    paint::{Role, paint},
};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    Icon,
    dock::{BasePanel, Panel, PanelControl, PanelEvent, PanelState},
    h_flex,
    menu::{PopupMenu, PopupMenuItem},
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::{
    motion,
    panes::{
        PaneDeps, SELECT_EASE, ease, ease_id, mix,
        problems::{self, BUILD_ORIGIN, tile},
    },
    settings::{self, Settings},
    theme::{Tokens, tokens},
};

pub const PANEL_NAME: &str = "dove.build";

/// Log lines kept; older ones are dropped.
const MAX_LINES: usize = 20_000;
/// A log row: the design's 19px line and the 1px between lines, so the
/// failure bar runs unbroken down consecutive failed lines.
const ROW_HEIGHT: Pixels = px(20.);
/// The log's left and right inset.
const LOG_PAD: f32 = 16.;
/// How far an unfolded command's rows sit in from the log's other lines.
const COMMAND_INDENT: f32 = 16.;
/// The advance of a 12px JetBrains Mono glyph (600 of 1000 units), for
/// wrapping an unfolded command to the log's width.
const MONO_ADVANCE: f32 = 7.2;
/// An unfolded command wraps at no fewer columns than this.
const MIN_COLUMNS: usize = 40;
/// How often the duration counts up while a build runs.
const TICK: Duration = Duration::from_millis(100);
/// Events applied per update, so a flood of output still lets frames through.
const BATCH: usize = 512;
/// The progress bar's width.
const BAR_WIDTH: f32 = 160.;
/// The sweep shown when the build reports no total.
const SWEEP_WIDTH: f32 = 48.;
const SWEEP_PERIOD: Duration = Duration::from_millis(1400);

/// What colours a stretch of a log line.
#[derive(Clone, Copy)]
enum Ink {
    /// The line's colour.
    Plain,
    Role(Role),
    Ansi(ansi::Color),
}

struct LogSpan {
    range: Range<usize>,
    ink: Ink,
    bold: bool,
    italic: bool,
    underline: bool,
    dim: bool,
}

/// One line of the log, styled once when it arrives.
struct LogLine {
    text: SharedString,
    spans: Box<[LogSpan]>,
    /// The line reports a failure (the margin bar).
    failure: bool,
    /// A ninja `FAILED:` line, waiting for the command ninja echoes next.
    awaits_command: bool,
    /// The failed command, folded behind the line's "› command".
    command: Option<SharedString>,
    /// How many rows of the command are unfolded below the line.
    unfolded: usize,
    /// One of the rows of an unfolded command.
    command_row: bool,
}

impl LogLine {
    fn new(raw: &str, trimmer: &RootTrimmer) -> Self {
        let raw = trimmer.trim(raw);
        let (text, colours) = ansi::parse(&raw);
        let painted = paint(&text);
        // The tool's own colours when it sent any; dove's otherwise.
        let spans: Box<[LogSpan]> = if colours.is_empty() {
            painted
                .spans
                .into_iter()
                .map(|span| LogSpan {
                    range: span.range,
                    ink: Ink::Role(span.role),
                    bold: span.bold,
                    italic: false,
                    underline: false,
                    dim: false,
                })
                .collect()
        } else {
            colours
                .into_iter()
                .map(|span| LogSpan {
                    range: span.range,
                    ink: span.style.fg.map_or(Ink::Plain, Ink::Ansi),
                    bold: span.style.bold,
                    italic: span.style.italic,
                    underline: span.style.underline,
                    dim: span.style.dim,
                })
                .collect()
        };
        Self {
            awaits_command: text.starts_with("FAILED: "),
            text: text.into(),
            spans,
            failure: painted.failure,
            command: None,
            unfolded: 0,
            command_row: false,
        }
    }

    /// One row of an unfolded command.
    fn unfolded_row(text: SharedString) -> Self {
        Self {
            spans: Box::new([LogSpan {
                range: 0..text.len(),
                ink: Ink::Role(Role::Muted),
                bold: false,
                italic: false,
                underline: false,
                dim: false,
            }]),
            text,
            failure: false,
            awaits_command: false,
            command: None,
            unfolded: 0,
            command_row: true,
        }
    }

    /// Whether the line is a command line ninja echoed: plain text with
    /// nothing dove or the tool coloured (no diagnostic, no progress).
    fn is_plain(&self) -> bool {
        self.spans.is_empty() && !self.failure && !self.text.trim().is_empty()
    }
}

/// `text` in rows of at most `columns` characters, broken between words
/// (a word longer than a row is cut).
fn wrap(text: &str, columns: usize) -> Vec<SharedString> {
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut len = 0;
    for word in text.split_whitespace() {
        let word_len = word.chars().count();
        if len > 0 && len + 1 + word_len > columns {
            rows.push(std::mem::take(&mut row).into());
            len = 0;
        }
        if len > 0 {
            row.push(' ');
            len += 1;
        }
        let mut rest = word;
        let mut rest_len = word_len;
        while len + rest_len > columns {
            let take = columns - len;
            let cut = rest.char_indices().nth(take).map_or(rest.len(), |(at, _)| at);
            row.push_str(&rest[..cut]);
            rows.push(std::mem::take(&mut row).into());
            len = 0;
            rest = &rest[cut..];
            rest_len -= take;
        }
        row.push_str(rest);
        len += rest_len;
    }
    if !row.is_empty() {
        rows.push(row.into());
    }
    rows
}

fn role_color(role: Role, t: &Tokens) -> Hsla {
    match role {
        Role::Muted => t.text_muted,
        Role::Strong => t.text,
        Role::Location => t.link,
        Role::Error => t.danger,
        Role::Warning => t.warning,
        Role::Note => t.link,
        Role::Success => t.status_done,
    }
}

fn ansi_color(color: ansi::Color, t: &Tokens) -> Hsla {
    let rgb_color = |r: u8, g: u8, b: u8| -> Hsla { rgb(((r as u32) << 16) | ((g as u32) << 8) | b as u32).into() };
    match color {
        ansi::Color::Ansi(index) => t.terminal_ansi[(index & 15) as usize],
        ansi::Color::Indexed(index) => {
            let (r, g, b) = ansi::indexed_rgb(index);
            rgb_color(r, g, b)
        }
        ansi::Color::Rgb(r, g, b) => rgb_color(r, g, b),
    }
}

fn highlight(span: &LogSpan, t: &Tokens) -> HighlightStyle {
    let color = match span.ink {
        Ink::Plain => None,
        Ink::Role(role) => Some(role_color(role, t)),
        Ink::Ansi(color) => Some(ansi_color(color, t)),
    };
    HighlightStyle {
        color: color.map(|color| if span.dim { color.opacity(0.6) } else { color }),
        font_weight: span.bold.then_some(FontWeight::BOLD),
        font_style: span.italic.then_some(FontStyle::Italic),
        underline: span.underline.then(|| UnderlineStyle {
            thickness: px(1.),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[derive(Clone, Copy)]
struct Finish {
    success: bool,
    duration: Duration,
}

/// The current (or last) run.
pub struct Run {
    /// Counts runs since dove started, so listeners can tell them apart.
    pub id: u64,
    pub job: Job,
    root: PathBuf,
    /// Takes `root` out of the paths in the log.
    trimmer: RootTrimmer,
    command: SharedString,
    lines: VecDeque<LogLine>,
    progress: Option<(u32, Option<u32>)>,
    started: Instant,
    finished: Option<Finish>,
    stopped: bool,
    /// How many diagnostics the run reported.
    diagnostics: usize,
    /// What the run reported (errors and warnings), in order, for the Run
    /// view's lists of them.
    reported: Vec<dove_build::Diagnostic>,
    /// An agent's `build` tool runs it ([`mirror`]), not the user.
    by_agent: bool,
    /// The task it runs when it is not Build, Check or Test
    /// ([`start_task`]): its command ("cargo clippy").
    task: Option<SharedString>,
    /// The progress the header last drew, and its "142 / 388".
    progress_label: ((u32, Option<u32>), SharedString),
    /// The tenths of a second the header last drew, and its "12.4s".
    duration_label: (u64, SharedString),
}

impl Run {
    fn new(id: u64, job: Job, root: PathBuf) -> Self {
        Self {
            id,
            job,
            trimmer: RootTrimmer::new(&root),
            root,
            command: SharedString::new_static(job.label()),
            lines: VecDeque::new(),
            progress: None,
            started: Instant::now(),
            finished: None,
            stopped: false,
            diagnostics: 0,
            reported: Vec::new(),
            by_agent: false,
            task: None,
            progress_label: ((0, None), SharedString::default()),
            duration_label: (u64::MAX, SharedString::default()),
        }
    }

    fn push_line(&mut self, raw: &str) {
        let line = LogLine::new(raw, &self.trimmer);
        // Ninja echoes the failed command (one very long line) after
        // `FAILED:`; it folds behind that line instead.
        if let Some(failed) = self.lines.back_mut().filter(|last| last.awaits_command) {
            failed.awaits_command = false;
            if line.is_plain() {
                failed.command = Some(line.text);
                return;
            }
        }
        while self.lines.len() >= MAX_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
    }

    /// Unfold the command behind line `ix` into rows of `columns`, or fold
    /// it away again.
    fn toggle_command(&mut self, ix: usize, columns: usize) {
        let Some(line) = self.lines.get_mut(ix) else {
            return;
        };
        let Some(command) = line.command.clone() else {
            return;
        };
        if line.unfolded > 0 {
            let rows = std::mem::take(&mut line.unfolded);
            let end = (ix + 1 + rows).min(self.lines.len());
            self.lines.drain(ix + 1..end);
        } else {
            let rows = wrap(&command, columns);
            line.unfolded = rows.len();
            for (offset, row) in rows.into_iter().enumerate() {
                self.lines.insert(ix + 1 + offset, LogLine::unfolded_row(row));
            }
        }
    }

    fn elapsed(&self) -> Duration {
        self.finished.map_or_else(|| self.started.elapsed(), |finish| finish.duration)
    }

    /// "12.4s", "3m 07s".
    fn duration_label(&mut self) -> SharedString {
        let tenths = (self.elapsed().as_millis() / 100) as u64;
        if self.duration_label.0 != tenths {
            let label = if tenths < 600 {
                format!("{}.{}s", tenths / 10, tenths % 10)
            } else {
                let seconds = tenths / 10;
                format!("{}m {:02}s", seconds / 60, seconds % 60)
            };
            self.duration_label = (tenths, label.into());
        }
        self.duration_label.1.clone()
    }

    /// "142 / 388", or "12 crates" for cargo (which gives no total).
    fn progress_label(&mut self) -> Option<SharedString> {
        let progress = self.progress?;
        if self.progress_label.0 != progress || self.progress_label.1.is_empty() {
            let label = match progress {
                // Make's `[ 42%]` (and a ninja build of exactly 100 steps).
                (done, Some(100)) => format!("{done}%"),
                (done, Some(total)) => format!("{done} / {total}"),
                (1, None) => "1 crate".to_owned(),
                (done, None) => format!("{done} crates"),
            };
            self.progress_label = (progress, label.into());
        }
        Some(self.progress_label.1.clone())
    }

    /// How long it ran (so far, while it runs).
    pub fn elapsed_time(&self) -> Duration {
        self.elapsed()
    }

    /// The command it runs ("cargo build").
    pub fn command(&self) -> &SharedString {
        &self.command
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Steps done and, when known, in all ("148 of 212 crates").
    pub fn steps(&self) -> Option<(u32, Option<u32>)> {
        self.progress
    }

    /// `None` while it runs; whether it succeeded once it ended (a stopped
    /// run did not).
    pub fn outcome(&self) -> Option<bool> {
        self.finished.map(|finish| finish.success && !self.stopped)
    }

    pub fn was_stopped(&self) -> bool {
        self.stopped
    }

    pub fn by_agent(&self) -> bool {
        self.by_agent
    }

    /// The task it runs ([`start_task`]), when not Build, Check or Test.
    pub fn task(&self) -> Option<&SharedString> {
        self.task.as_ref()
    }

    /// The errors and warnings it reported.
    pub fn reported(&self) -> &[dove_build::Diagnostic] {
        &self.reported
    }

    /// Its last `count` lines of output, as plain text.
    pub fn tail(&self, count: usize) -> Vec<SharedString> {
        let skip = self.lines.len().saturating_sub(count);
        self.lines.iter().skip(skip).filter(|line| !line.command_row).map(|line| line.text.clone()).collect()
    }
}

/// What the build runner tells the workspace.
#[derive(Clone, Copy, Debug)]
pub enum BuildsEvent {
    /// Run `run` ended on its own (not stopped), with `diagnostics` reported.
    Finished { run: u64, success: bool, diagnostics: usize },
}

/// The target Run builds and starts, and its configuration.
pub struct RunLabels {
    /// The target Run builds and starts.
    pub target: SharedString,
    /// Its configuration ("Debug"); none for go.
    pub config: Option<SharedString>,
}

/// What the project in `root` can run, and what is selected.
struct Targets {
    root: PathBuf,
    /// Its build system, once detected (`None` also when it has none).
    project: Option<Project>,
    /// `None` until first read.
    options: Option<RunOptions>,
    selection: Selection,
    /// `None` while there is nothing to run.
    labels: Option<Rc<RunLabels>>,
}

impl Targets {
    fn relabel(&mut self) {
        self.labels = match (&self.project, &self.options) {
            (Some(_), Some(options)) => options.target(&self.selection).map(|target| {
                Rc::new(RunLabels {
                    target: target.name.clone().into(),
                    config: options.config(&self.selection).map(|config| config.name.clone().into()),
                })
            }),
            _ => None,
        };
    }

    /// The selected configuration (and, `with_target`, the selected target)
    /// to build.
    fn scope(&self, with_target: bool) -> Scope {
        self.options
            .as_ref()
            .map(|options| options.scope(&self.selection, with_target))
            .unwrap_or_default()
    }
}

/// The app's build runner (one run at a time).
#[derive(Default)]
pub struct Builds {
    run: Option<Run>,
    handle: Option<BuildHandle>,
    /// Set to stop the run in progress when an agent's `build` tool runs it
    /// (see [`mirror`]), which has no handle here.
    external: Option<Arc<AtomicBool>>,
    task: Option<Task<()>>,
    ticker: Option<Task<()>>,
    /// The last job and what it was limited to, for Rerun and Build on save.
    last: Option<(Job, Scope)>,
    /// How long each job's last finished run took, for the Run view's
    /// task list ("cargo build  12s").
    durations: std::collections::HashMap<Job, Duration>,
    /// The same for the project's other tasks ([`start_task`]), by their
    /// command ("cargo clippy").
    task_durations: std::collections::HashMap<SharedString, Duration>,
    /// How many runs started, for [`Run::id`].
    runs: u64,
    build_on_save: bool,
    /// The folder last detected for the empty pane, and what it builds with.
    detected: Option<(PathBuf, Option<SharedString>)>,
    detect_task: Option<Task<()>>,
    targets: Option<Targets>,
    targets_task: Option<Task<()>>,
    /// Bumped whenever the targets, their labels or the selection change.
    run_generation: u64,
}

struct BuildsGlobal(Entity<Builds>);

impl Global for BuildsGlobal {}

impl EventEmitter<BuildsEvent> for Builds {}

/// The app's build runner (created on first use).
pub fn builds(cx: &mut App) -> Entity<Builds> {
    if let Some(builds) = cx.try_global::<BuildsGlobal>() {
        return builds.0.clone();
    }
    let builds = cx.new(|_| Builds::default());
    cx.set_global(BuildsGlobal(builds.clone()));
    builds
}

fn read_builds(cx: &App) -> Option<&Builds> {
    cx.try_global::<BuildsGlobal>().map(|builds| builds.0.read(cx))
}

/// Run `job` for the project in `root` in the selected configuration,
/// stopping any run in progress.
pub fn start(job: Job, root: PathBuf, cx: &mut App) {
    builds(cx).update(cx, |builds, cx| {
        let scope = builds.selected_scope(&root, false);
        builds.start(job, root, scope, cx);
    });
}

/// Run one of the project's tasks beyond Build, Check and Test (its
/// `plan` from [`dove_build::Project::more_tasks`]: cargo clippy, a
/// package script), stopping any run in progress.
pub fn start_task(plan: dove_build::Plan, root: PathBuf, cx: &mut App) {
    builds(cx).update(cx, |builds, cx| builds.start_plan(plan, root, cx));
}

/// Show a run of an agent's `build` tool: its `events` (from the tool's own
/// processes) stream into the pane and its diagnostics into Problems, like
/// a run of the pane's; Stop sets `stop`, which the tool kills the run on.
/// Stops any run in progress.
pub fn mirror(
    job: Job,
    root: PathBuf,
    command: String,
    events: smol::channel::Receiver<BuildEvent>,
    stop: Arc<AtomicBool>,
    cx: &mut App,
) {
    builds(cx).update(cx, |builds, cx| builds.mirror(job, root, command, events, stop, cx));
}

/// The configuration selected for the project in `root` (for an agent's
/// `build` tool); the build system's defaults for another project.
pub fn selected_scope(root: &Path, cx: &App) -> Scope {
    read_builds(cx).map(|builds| builds.selected_scope(root, false)).unwrap_or_default()
}

/// Apply a run's events to the builds as they arrive, in batches.
async fn follow(this: &WeakEntity<Builds>, events: smol::channel::Receiver<BuildEvent>, cx: &mut AsyncApp) {
    let mut batch = Vec::with_capacity(BATCH);
    while let Ok(event) = events.recv().await {
        batch.push(event);
        while batch.len() < BATCH
            && let Ok(event) = events.try_recv()
        {
            batch.push(event);
        }
        if this.update(cx, |this, cx| this.apply(&mut batch, cx)).is_err() {
            return;
        }
    }
}

/// Run the last job again (a build when nothing ran yet).
pub fn rerun(root: PathBuf, cx: &mut App) {
    builds(cx).update(cx, |builds, cx| builds.rerun(root, cx));
}

/// Stop the run in progress.
pub fn stop(cx: &mut App) {
    builds(cx).update(cx, |builds, cx| builds.stop(cx));
}

/// Whether a run is in progress.
pub fn is_running(cx: &App) -> bool {
    read_builds(cx).is_some_and(Builds::is_running)
}

/// The running build's progress (for the flight bar's build chip); `None`
/// when nothing runs.
pub fn progress(cx: &App) -> Option<(u32, Option<u32>)> {
    read_builds(cx).and_then(Builds::progress)
}

/// The id of the run in progress ([`Run::id`]).
pub fn running_id(cx: &App) -> Option<u64> {
    read_builds(cx).and_then(|builds| builds.run().filter(|run| run.finished.is_none()).map(|run| run.id))
}

/// Why run `run` will never send [`BuildsEvent::Finished`]: another run
/// took its place, or it was stopped; `None` while it may still finish.
pub fn replaced(run: u64, cx: &App) -> Option<&'static str> {
    replaced_by(read_builds(cx).and_then(Builds::run).map(|current| (current.id, current.stopped)), run)
}

/// [`replaced`] with the current run's id and whether it was stopped.
fn replaced_by(current: Option<(u64, bool)>, run: u64) -> Option<&'static str> {
    match current {
        Some((id, _)) if id != run => Some("Another build took the place of its build: run it again"),
        Some((_, true)) => Some("Its build was stopped"),
        Some(_) => None,
        None => Some("Its build was stopped"),
    }
}

/// The current (or last) run as the Projects views show it: which folder it
/// builds, its job, its progress while it runs, and how it ended.
#[derive(Clone, PartialEq)]
pub struct RunStatus {
    pub root: PathBuf,
    pub job: Job,
    pub progress: Option<(u32, Option<u32>)>,
    /// `None` while it runs; `Some(false)` also when it was stopped.
    pub success: Option<bool>,
}

/// The current (or last) run, see [`RunStatus`].
pub fn run_status(cx: &App) -> Option<RunStatus> {
    let run = read_builds(cx)?.run()?;
    Some(RunStatus {
        root: run.root.clone(),
        job: run.job,
        progress: run.progress.filter(|_| run.finished.is_none()),
        success: run.finished.map(|finish| finish.success && !run.stopped),
    })
}

/// A file of the project in `root` was saved: with Build on save on, run the
/// last job again (restarting a run in progress).
pub fn file_saved(root: PathBuf, cx: &mut App) {
    builds(cx).update(cx, |builds, cx| {
        if builds.build_on_save {
            builds.rerun(root, cx);
        }
    });
}

/// Work out (in the background) what the project in `root` can run, with
/// the selection stored for it. Again for the same folder, it refreshes
/// (after a build, which may have configured CMake).
pub fn load_targets(root: PathBuf, cx: &mut App) {
    builds(cx).update(cx, |builds, cx| builds.load_targets(root, cx));
}

/// The run configuration pill's labels; `None` while the project has
/// nothing to run.
pub fn run_labels(cx: &App) -> Option<Rc<RunLabels>> {
    read_builds(cx)?.targets.as_ref()?.labels.clone()
}

/// Whether the folder has a build system (so Test can run).
pub fn has_build_system(cx: &App) -> bool {
    read_builds(cx)
        .and_then(|builds| builds.targets.as_ref())
        .is_some_and(|targets| targets.project.is_some())
}

/// Whether what the folder builds and runs has been read (so "nothing to
/// run" means it, not "still reading").
pub fn targets_read(cx: &App) -> bool {
    read_builds(cx)
        .and_then(|builds| builds.targets.as_ref())
        .is_some_and(|targets| targets.options.is_some())
}

/// Counts changes to what [`run_labels`] and [`has_build_system`] say, so
/// the workspace redraws the top strip only when they changed.
pub fn run_generation(cx: &App) -> u64 {
    read_builds(cx).map_or(0, |builds| builds.run_generation)
}

/// Pick the target and configuration Run uses, and keep them for the
/// project.
pub fn select_run(selection: Selection, cx: &mut App) {
    builds(cx).update(cx, |builds, cx| builds.select_run(selection, cx));
}

/// Build the selected run target of the project in `root`, in the selected
/// configuration: the run's id, or why there is nothing to run.
pub fn build_for_run(root: PathBuf, cx: &mut App) -> Result<u64, String> {
    builds(cx).update(cx, |builds, cx| {
        let targets = builds
            .targets
            .as_ref()
            .filter(|targets| targets.root == root)
            .ok_or("Still reading what the project builds")?;
        let options = targets.options.as_ref().ok_or("Still reading what the project builds")?;
        if targets.project.is_none() {
            return Err(format!("No build system found in {}", root.display()));
        }
        if options.targets.is_empty() {
            return Err(format!("{} builds no executable to run", options.name));
        }
        let scope = targets.scope(true);
        builds.start(Job::Build, root, scope, cx);
        Ok(builds.runs)
    })
}

/// Whether the project in `root` is a CMake project never configured (a
/// fresh checkout with no build folder): it has nothing to run until a
/// build configures it.
pub fn unconfigured(root: &Path, cx: &App) -> bool {
    read_builds(cx)
        .and_then(|builds| builds.targets.as_ref())
        .filter(|targets| targets.root == root)
        .and_then(|targets| targets.project.as_ref())
        .is_some_and(|project| project.system == dove_build::System::CMake { build_dir: None })
}

/// Build the whole project in `root`, in the selected configuration, for a
/// program of launch.json: the run's id, `None` when the folder has no
/// build system (nothing to build first), or why it can't now.
pub fn build_project(root: PathBuf, cx: &mut App) -> Result<Option<u64>, String> {
    builds(cx).update(cx, |builds, cx| {
        let targets = builds
            .targets
            .as_ref()
            .filter(|targets| targets.root == root)
            .ok_or("Still reading what the project builds")?;
        if targets.project.is_none() {
            return Ok(None);
        }
        let scope = targets.scope(false);
        builds.start(Job::Build, root, scope, cx);
        Ok(Some(builds.runs))
    })
}

/// How to start the selected run target once it is built.
pub fn run_command(cx: &App) -> Result<RunCommand, String> {
    let targets = read_builds(cx)
        .and_then(|builds| builds.targets.as_ref())
        .ok_or("Still reading what the project builds")?;
    let project = targets.project.as_ref().ok_or("No build system found")?;
    let options = targets.options.as_ref().ok_or("Still reading what the project builds")?;
    options.run_command(project, &targets.selection)
}

/// What Run starts, for the debugger's launch configuration: the project,
/// what it runs and the selection. `None` while it is being read, or when
/// the folder has no build system.
pub fn run_target(cx: &App) -> Option<(Project, RunOptions, Selection)> {
    let targets = read_builds(cx)?.targets.as_ref()?;
    Some((targets.project.clone()?, targets.options.clone()?, targets.selection.clone()))
}

impl Builds {
    pub fn run(&self) -> Option<&Run> {
        self.run.as_ref()
    }

    pub fn is_running(&self) -> bool {
        self.run.as_ref().is_some_and(|run| run.finished.is_none())
    }

    pub fn build_on_save(&self) -> bool {
        self.build_on_save
    }

    /// "142/388" for the flight bar's build chip while a build runs.
    pub fn progress(&self) -> Option<(u32, Option<u32>)> {
        self.run.as_ref().filter(|run| run.finished.is_none()).and_then(|run| run.progress)
    }

    pub fn set_build_on_save(&mut self, on: bool, cx: &mut Context<Self>) {
        self.build_on_save = on;
        cx.notify();
    }

    /// How long `job`'s last finished run took.
    pub fn last_duration(&self, job: Job) -> Option<Duration> {
        self.durations.get(&job).copied()
    }

    /// How long the last finished run of the task `command` took.
    pub fn last_task_duration(&self, command: &str) -> Option<Duration> {
        self.task_durations.get(command).copied()
    }

    /// See [`start_task`].
    fn start_plan(&mut self, plan: dove_build::Plan, root: PathBuf, cx: &mut Context<Self>) {
        self.stop_current();
        self.begin_run(plan.job, root, cx);
        if let Some(run) = self.run.as_mut() {
            run.task = Some(plan.command.clone().into());
        }
        if let Some(events) = self.begin(Ok(plan), cx) {
            self.task = Some(cx.spawn(async move |this, cx| follow(&this, events, cx).await));
        }
    }

    /// The selected configuration (and target) for the project in `root`;
    /// the build system's defaults before the targets are read.
    fn selected_scope(&self, root: &Path, with_target: bool) -> Scope {
        self.targets
            .as_ref()
            .filter(|targets| targets.root == root)
            .map(|targets| targets.scope(with_target))
            .unwrap_or_default()
    }

    fn rerun(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        let (job, scope) = match self.last.clone() {
            Some(last) => last,
            None => (Job::Build, self.selected_scope(&root, false)),
        };
        self.start(job, root, scope, cx);
    }

    fn start(&mut self, job: Job, root: PathBuf, scope: Scope, cx: &mut Context<Self>) {
        self.stop_current();
        self.last = Some((job, scope.clone()));
        self.begin_run(job, root.clone(), cx);

        let plan = cx.background_executor().spawn(async move {
            match dove_build::detect(&root) {
                Some(project) => project.plan_in(job, &scope),
                None => Err(format!(
                    "No build system found in {}: dove looks for Cargo.toml, CMakeLists.txt, build.ninja, a Makefile, go.mod or package.json scripts",
                    root.display()
                )),
            }
        });
        self.task = Some(cx.spawn(async move |this, cx| {
            let plan = plan.await;
            let Ok(Some(events)) = this.update(cx, |this, cx| this.begin(plan, cx)) else {
                return;
            };
            follow(&this, events, cx).await;
        }));
    }

    /// See [`mirror`].
    fn mirror(
        &mut self,
        job: Job,
        root: PathBuf,
        command: String,
        events: smol::channel::Receiver<BuildEvent>,
        stop: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) {
        self.stop_current();
        self.begin_run(job, root, cx);
        if let Some(run) = self.run.as_mut() {
            run.command = command.into();
            run.by_agent = true;
        }
        self.external = Some(stop);
        self.task = Some(cx.spawn(async move |this, cx| follow(&this, events, cx).await));
    }

    /// Stop the run in progress, whoever runs it, and forget its task.
    fn stop_current(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.stop();
        }
        if let Some(stop) = self.external.take() {
            stop.store(true, Ordering::SeqCst);
        }
        self.task = None;
    }

    /// A new run of `job` in `root`: its problems cleared, the header
    /// ticking while it runs.
    fn begin_run(&mut self, job: Job, root: PathBuf, cx: &mut Context<Self>) {
        problems::store(cx).update(cx, |problems, cx| problems.clear(BUILD_ORIGIN, cx));
        self.runs += 1;
        self.run = Some(Run::new(self.runs, job, root));
        cx.notify();
        self.ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                let running = this
                    .update(cx, |this, cx| {
                        let running = this.is_running();
                        if running {
                            cx.notify();
                        }
                        running
                    })
                    .unwrap_or(false);
                if !running {
                    break;
                }
            }
        }));
    }

    /// The plan is ready: start it, or show why there is none.
    fn begin(
        &mut self,
        plan: Result<dove_build::Plan, String>,
        cx: &mut Context<Self>,
    ) -> Option<smol::channel::Receiver<BuildEvent>> {
        let run = self.run.as_mut()?;
        if run.stopped {
            return None;
        }
        match plan {
            Ok(plan) => {
                run.command = plan.command.clone().into();
                let handle = dove_build::spawn(plan);
                let events = handle.events.clone();
                self.handle = Some(handle);
                cx.notify();
                Some(events)
            }
            Err(message) => {
                run.push_line(&format!("error: {message}"));
                run.finished = Some(Finish {
                    success: false,
                    duration: run.started.elapsed(),
                });
                cx.notify();
                None
            }
        }
    }

    fn apply(&mut self, batch: &mut Vec<BuildEvent>, cx: &mut Context<Self>) {
        let Some(run) = self.run.as_mut() else {
            batch.clear();
            return;
        };
        let mut diagnostics = Vec::new();
        let mut finished = None;
        for event in batch.drain(..) {
            match event {
                BuildEvent::Started { command } => run.command = command.into(),
                BuildEvent::Line(line) => run.push_line(&line),
                BuildEvent::Diagnostic(diagnostic) => diagnostics.push(diagnostic),
                BuildEvent::Progress { done, total } => run.progress = Some((done, total)),
                BuildEvent::Finished { success, duration } => {
                    run.finished = Some(Finish { success, duration });
                    finished = Some(success);
                    self.handle = None;
                    self.external = None;
                }
            }
        }
        run.diagnostics += diagnostics.len();
        run.reported.extend(diagnostics.iter().cloned());
        if let Some(finish) = run.finished.filter(|_| finished.is_some() && !run.stopped) {
            match &run.task {
                Some(task) => self.task_durations.insert(task.clone(), finish.duration),
                None => self.durations.insert(run.job, finish.duration),
            };
        }
        let event = finished
            .filter(|_| !run.stopped)
            .map(|success| BuildsEvent::Finished {
                run: run.id,
                success,
                diagnostics: run.diagnostics,
            });
        let root = run.root.clone();
        if !diagnostics.is_empty() {
            problems::store(cx).update(cx, |problems, cx| problems.extend(BUILD_ORIGIN, diagnostics, &root, cx));
        }
        // A build may have configured the project: read its targets again,
        // when they are the ones shown (another project's build doesn't
        // take the run pill over).
        if finished.is_some() && self.targets.as_ref().is_some_and(|targets| targets.root == root) {
            self.load_targets(root, cx);
        }
        // After the store has the run's last problems.
        if let Some(event) = event {
            cx.emit(event);
        }
        cx.notify();
    }

    pub fn stop(&mut self, cx: &mut Context<Self>) {
        let Some(run) = self.run.as_mut().filter(|run| run.finished.is_none()) else {
            return;
        };
        run.stopped = true;
        match (&self.handle, &self.external) {
            // The run ends with its Finished event once the processes are gone.
            (Some(handle), _) => handle.stop(),
            // An agent's run: the tool kills it and sends Finished.
            (None, Some(stop)) => stop.store(true, Ordering::SeqCst),
            // Still working out the plan.
            (None, None) => {
                self.task = None;
                run.finished = Some(Finish {
                    success: false,
                    duration: run.started.elapsed(),
                });
            }
        }
        cx.notify();
    }

    fn clear_log(&mut self, cx: &mut Context<Self>) {
        if let Some(run) = self.run.as_mut() {
            run.lines.clear();
            cx.notify();
        }
    }

    fn toggle_command(&mut self, ix: usize, columns: usize, cx: &mut Context<Self>) {
        if let Some(run) = self.run.as_mut() {
            run.toggle_command(ix, columns);
            cx.notify();
        }
    }

    fn load_targets(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        if self.targets.as_ref().is_none_or(|targets| targets.root != root) {
            let selection = Settings::load()
                .run_configs
                .remove(&settings::project_key(&root))
                .unwrap_or_default();
            self.targets = Some(Targets {
                root: root.clone(),
                project: None,
                options: None,
                selection,
                labels: None,
            });
            self.run_generation += 1;
            cx.notify();
        }
        let read_root = root.clone();
        let read = cx.background_executor().spawn(async move {
            let project = dove_build::detect(&read_root);
            let options = project.as_ref().map(Project::run_options).unwrap_or_default();
            (project, options)
        });
        self.targets_task = Some(cx.spawn(async move |this, cx| {
            let (project, options) = read.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(targets) = this.targets.as_mut().filter(|targets| targets.root == root) {
                    targets.project = project;
                    targets.options = Some(options);
                    targets.relabel();
                    this.run_generation += 1;
                    cx.notify();
                }
            });
        }));
    }

    fn select_run(&mut self, selection: Selection, cx: &mut Context<Self>) {
        let Some(targets) = self.targets.as_mut() else {
            return;
        };
        targets.selection = selection;
        targets.relabel();
        self.run_generation += 1;
        cx.notify();
        let mut stored = Settings::load();
        let key = settings::project_key(&targets.root);
        if targets.selection == Selection::default() {
            stored.run_configs.remove(&key);
        } else {
            stored.run_configs.insert(key, targets.selection.clone());
        }
        if let Err(err) = stored.save() {
            log::warn!("could not save settings: {err:#}");
        }
    }

    /// Work out (in the background) what `root` builds with, for the empty
    /// pane.
    fn detect(&mut self, root: &Path, cx: &mut Context<Self>) {
        if self.detected.as_ref().is_some_and(|(detected, _)| detected == root) {
            return;
        }
        self.detected = Some((root.to_path_buf(), None));
        let root = root.to_path_buf();
        let detect = cx
            .background_executor()
            .spawn(async move { dove_build::detect(&root).map(|project| project.label()) });
        self.detect_task = Some(cx.spawn(async move |this, cx| {
            let label = detect.await;
            let _ = this.update(cx, |this, cx| {
                if let Some((_, detected)) = this.detected.as_mut() {
                    *detected = Some(match label {
                        Some(label) => format!("{label} project").into(),
                        None => SharedString::new_static("No build system found"),
                    });
                    cx.notify();
                }
            });
        }));
    }
}

pub struct BuildPanel {
    deps: PaneDeps,
    builds: Entity<Builds>,
    focus_handle: FocusHandle,
    scroll: UniformListScrollHandle,
    /// How many lines the log had when it last scrolled.
    shown_lines: usize,
    /// The log's width at the last layout, for wrapping an unfolded command.
    log_width: Rc<Cell<Pixels>>,
    _subscriptions: Vec<Subscription>,
}

impl BuildPanel {
    pub fn new(deps: PaneDeps, _: &mut Window, cx: &mut Context<Self>) -> Self {
        let builds = builds(cx);
        let subscriptions = vec![cx.observe(&builds, |this, _, cx| this.follow(cx))];
        let shown_lines = builds.read(cx).run().map_or(0, |run| run.lines.len());
        let this = Self {
            deps,
            builds,
            focus_handle: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            shown_lines,
            log_width: Rc::new(Cell::new(px(0.))),
            _subscriptions: subscriptions,
        };
        if shown_lines > 0 {
            this.scroll.scroll_to_item(shown_lines - 1, ScrollStrategy::Bottom);
        }
        this
    }

    fn root(&self, cx: &App) -> PathBuf {
        self.deps.project.read(cx).root().to_path_buf()
    }

    /// New output: keep the newest line in view, unless the log was
    /// scrolled up to read something.
    fn follow(&mut self, cx: &mut Context<Self>) {
        let count = self.builds.read(cx).run().map_or(0, |run| run.lines.len());
        if count != self.shown_lines {
            let at_end = count < self.shown_lines || self.scroll.is_scrolled_to_end().unwrap_or(true);
            self.shown_lines = count;
            if at_end && count > 0 {
                self.scroll.scroll_to_item(count - 1, ScrollStrategy::Bottom);
            }
        }
        cx.notify();
    }

    /// Unfold (or fold) the failed command behind line `ix`, wrapped to the
    /// log's width.
    fn toggle_command(&mut self, ix: usize, cx: &mut Context<Self>) {
        let text_width = f32::from(self.log_width.get()) - 2. * LOG_PAD - COMMAND_INDENT;
        let columns = ((text_width / MONO_ADVANCE) as usize).max(MIN_COLUMNS);
        self.builds.update(cx, |builds, cx| builds.toggle_command(ix, columns, cx));
        // The rows went in below the line: keep the view where it is.
        self.shown_lines = self.builds.read(cx).run().map_or(0, |run| run.lines.len());
    }

    fn render_line(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let t = tokens(cx);
        let Some(line) = self.builds.read(cx).run().and_then(|run| run.lines.get(ix)) else {
            return Empty.into_any_element();
        };
        let command = line.command.is_some().then(|| {
            let unfolded = line.unfolded > 0;
            h_flex()
                .id(("build-command", ix))
                .flex_none()
                .ml(px(12.))
                .gap(px(4.))
                .text_color(t.text_muted)
                .cursor_pointer()
                .hover(|style| style.text_color(t.text_secondary))
                .child(
                    Icon::new(IconName::ChevronRight)
                        .size(px(12.))
                        .rotate(radians(if unfolded { FRAC_PI_2 } else { 0. })),
                )
                .child("command")
                .tooltip(move |window, cx| {
                    Tooltip::new(if unfolded { "Hide the command" } else { "Show the command that failed" })
                        .build(window, cx)
                })
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_command(ix, cx)))
        });
        div()
            .relative()
            .w_full()
            .h(ROW_HEIGHT)
            // An unfolded command's rows sit in from the line they belong to.
            .pl(px(if line.command_row { LOG_PAD + COMMAND_INDENT } else { LOG_PAD }))
            .pr(px(LOG_PAD))
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .when(line.failure, |this| {
                this.child(div().absolute().left_0().top_0().bottom_0().w(px(4.)).bg(t.danger))
            })
            .child(
                StyledText::new(line.text.clone())
                    .with_highlights(line.spans.iter().map(|span| (span.range.clone(), highlight(span, &t)))),
            )
            .children(command)
            .into_any_element()
    }

    /// A header button: Stop, Rerun, Build.
    fn header_button(
        id: &'static str,
        icon: IconName,
        label: &'static str,
        t: &Tokens,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Stateful<Div> {
        h_flex()
            .id(id)
            .flex_none()
            .gap(px(6.))
            .px(px(10.))
            .py(px(4.))
            .rounded(px(8.))
            .bg(t.raised_bg)
            .cursor_pointer()
            .font_weight(FontWeight::NORMAL)
            .text_size(px(12.))
            .text_color(t.text_secondary)
            .hover(|style| style.bg(t.hover_bg).text_color(t.text))
            .child(Icon::new(icon).size(px(12.)))
            .child(label)
            .on_click(on_click)
    }

    fn render_progress(&self, run_progress: Option<(u32, Option<u32>)>, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let t = tokens(cx);
        let id = cx.entity_id().as_u64();
        let bar = div()
            .relative()
            .flex_none()
            .w(px(BAR_WIDTH))
            .h(px(6.))
            .rounded(px(3.))
            .bg(t.border)
            .overflow_hidden();
        match run_progress {
            Some((done, Some(total))) if total > 0 => {
                let fraction = (done as f32 / total as f32).clamp(0., 1.);
                let width = ease(ease_id("build-progress", id), fraction, SELECT_EASE, window, cx);
                bar.child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .h_full()
                        .w(px(BAR_WIDTH * width))
                        .rounded(px(3.))
                        .bg(t.accent),
                )
            }
            // No total (cargo): a sweep, or a still bar without motion.
            _ if cx.reduce_motion() => bar.child(div().absolute().inset_0().bg(t.accent.opacity(0.35))),
            _ => bar.child(
                div()
                    .absolute()
                    .top_0()
                    .h_full()
                    .w(px(SWEEP_WIDTH))
                    .rounded(px(3.))
                    .bg(t.accent)
                    .with_animation(
                        ElementId::NamedInteger("build-progress-sweep".into(), id),
                        Animation::new(motion::duration(SWEEP_PERIOD, cx).max(SWEEP_PERIOD / 2))
                            .repeat()
                            .with_easing(ease_in_out),
                        |sweep, p| sweep.left(px(-SWEEP_WIDTH + (BAR_WIDTH + SWEEP_WIDTH) * p)),
                    ),
            ),
        }
    }

    fn render_empty(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = tokens(cx);
        let root = self.root(cx);
        self.builds.update(cx, |builds, cx| builds.detect(&root, cx));
        let detected = self
            .builds
            .read(cx)
            .detected
            .as_ref()
            .and_then(|(_, label)| label.clone())
            .unwrap_or_else(|| SharedString::new_static("Looking for a build system…"));
        let name = self.deps.project.read(cx).name();
        let job_button = |job: Job, primary: bool| {
            let root = root.clone();
            div()
                .id(job.label())
                .px(px(12.))
                .py(px(5.))
                .rounded(px(8.))
                .when(primary, |this| this.bg(t.accent_tint).text_color(t.accent))
                .when(!primary, |this| {
                    this.border_1().border_color(t.border_strong).text_color(t.text_secondary)
                })
                .text_size(px(12.))
                .cursor_pointer()
                .hover(|style| style.bg(t.hover_bg).text_color(t.text))
                .child(job.label())
                .on_click(move |_, _, cx| start(job, root.clone(), cx))
        };
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap(px(8.))
            .p(px(16.))
            .child(tile(IconName::Hammer, t.accent))
            .child(
                div()
                    .text_size(t.row_size)
                    .text_color(t.text_secondary)
                    .child(format!("Build, check or test {name}")),
            )
            .child(div().text_size(px(12.)).text_color(t.text_muted).child(detected))
            .child(
                h_flex()
                    .gap(px(6.))
                    .pt(px(4.))
                    .child(job_button(Job::Build, true))
                    .child(job_button(Job::Check, false))
                    .child(job_button(Job::Test, false)),
            )
    }
}

impl EventEmitter<PanelEvent> for BuildPanel {}

impl Focusable for BuildPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for BuildPanel {
    fn panel_name(&self) -> &'static str {
        PANEL_NAME
    }

    fn dump(&self, _: &App) -> PanelState {
        PanelState::new(PANEL_NAME)
    }
}

impl Panel for BuildPanel {
    fn tab_name(&self, _: &App) -> Option<SharedString> {
        Some("Build".into())
    }

    /// The tile (clay while it runs or before, green once it passed, red once
    /// it failed), the job, and the command it runs. Colour and weight of the
    /// job come from the tab.
    fn title(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = tokens(cx);
        let builds = self.builds.read(cx);
        let (label, command, state) = match builds.run() {
            Some(run) => (
                run.job.label(),
                Some(run.command.clone()),
                match run.finished {
                    None => 0.,
                    Some(finish) if finish.success => 1.,
                    Some(_) => -1.,
                },
            ),
            None => ("Build", None, 0.),
        };
        // -1 failed, 0 running or idle, 1 passed; eased between.
        let state = ease(ease_id("build-state", cx.entity_id().as_u64()), state, SELECT_EASE, window, cx);
        let color = if state < 0. {
            mix(t.accent, t.danger, -state)
        } else {
            mix(t.accent, t.status_done, state)
        };
        h_flex()
            .gap(px(8.))
            .min_w_0()
            .child(tile(IconName::Hammer, color))
            .child(div().flex_none().child(label))
            .when_some(command, |this, command| {
                this.child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .font_family(t.mono_font.clone())
                        .text_size(px(12.))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(t.text_muted)
                        .child(command),
                )
            })
    }

    /// Progress, duration, Stop (or Rerun) and Build on save.
    fn title_suffix(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let t = tokens(cx);
        let (running, progress, progress_label, duration, outcome, build_on_save) =
            self.builds.update(cx, |builds, _| {
                let build_on_save = builds.build_on_save;
                match builds.run.as_mut() {
                    Some(run) => (
                        run.finished.is_none(),
                        run.progress,
                        run.progress_label(),
                        Some(run.duration_label()),
                        run.finished.map(|finish| (finish.success, run.stopped)),
                        build_on_save,
                    ),
                    None => (false, None, None, None, None, build_on_save),
                }
            });
        let mono = |text: SharedString, color: Hsla| {
            div()
                .flex_none()
                .font_family(t.mono_font.clone())
                .text_size(px(12.))
                .text_color(color)
                .child(text)
        };
        let outcome_badge = outcome.map(|(success, stopped)| {
            let (icon, label, color) = match (success, stopped) {
                (true, _) => (IconName::CircleCheck, "Passed", t.status_done),
                (false, true) => (IconName::Square, "Stopped", t.text_muted),
                (false, false) => (IconName::CircleX, "Failed", t.danger),
            };
            h_flex()
                .flex_none()
                .gap(px(5.))
                .text_size(px(12.))
                .font_weight(FontWeight::NORMAL)
                .text_color(color)
                .child(Icon::new(icon).size(px(12.)))
                .child(label)
        });
        let root = self.root(cx);
        let action = if running {
            Self::header_button("build-stop", IconName::Square, "Stop", &t, |_, _, cx| stop(cx))
        } else if outcome.is_some() {
            Self::header_button("build-rerun", IconName::RotateCw, "Rerun", &t, move |_, _, cx| {
                rerun(root.clone(), cx)
            })
        } else {
            Self::header_button("build-run", IconName::Play, "Build", &t, move |_, _, cx| {
                start(Job::Build, root.clone(), cx)
            })
        };
        let on = ease(
            ease_id("build-on-save", cx.entity_id().as_u64()),
            if build_on_save { 1. } else { 0. },
            SELECT_EASE,
            window,
            cx,
        );
        let builds = self.builds.clone();
        let save_toggle = h_flex()
            .id("build-on-save")
            .flex_none()
            .gap(px(6.))
            // With the 1px border, the design's 4px × 10px padding.
            .px(px(9.))
            .py(px(3.))
            .rounded(px(8.))
            .border_1()
            .border_color(mix(t.border_strong, t.accent_border, on))
            .bg(t.accent_tint.opacity(on))
            .cursor_pointer()
            .font_weight(FontWeight::NORMAL)
            .text_size(px(12.))
            .text_color(mix(t.text_secondary, t.accent, on))
            .child(Icon::new(IconName::RotateCcw).size(px(12.)))
            .child("Build on save")
            .tooltip(move |window, cx| {
                Tooltip::new(if build_on_save {
                    "Saving a file reruns the last job · on"
                } else {
                    "Saving a file reruns the last job · off"
                })
                .build(window, cx)
            })
            .on_click(move |_, _, cx| {
                builds.update(cx, |builds, cx| {
                    let on = !builds.build_on_save();
                    builds.set_build_on_save(on, cx);
                })
            });
        let bar = running.then(|| self.render_progress(progress, window, cx));
        Some(
            h_flex()
                .gap(px(8.))
                .when_some(progress_label.filter(|_| running), |this, label| this.child(mono(label, t.text_secondary)))
                .children(bar)
                .children(outcome_badge)
                .when_some(duration, |this, duration| this.child(mono(duration, t.text_muted)))
                .child(action)
                .child(save_toggle),
        )
    }

    /// Build, Check, Test and Clear output, in the header's ⋯ menu.
    fn dropdown_menu(&mut self, menu: PopupMenu, _: &mut Window, cx: &mut Context<Self>) -> PopupMenu {
        let job_item = |job: Job, icon: IconName| {
            let project = self.deps.project.clone();
            PopupMenuItem::new(job.label()).icon(icon).on_click(move |_, _, cx| {
                let root = project.read(cx).root().to_path_buf();
                start(job, root, cx);
            })
        };
        let has_log = self.builds.read(cx).run().is_some_and(|run| !run.lines.is_empty());
        let builds = self.builds.clone();
        menu.item(job_item(Job::Build, IconName::Hammer))
            .item(job_item(Job::Check, IconName::ListChecks))
            .item(job_item(Job::Test, IconName::FlaskConical))
            .separator()
            .item(
                PopupMenuItem::new("Clear output")
                    .icon(IconName::Eraser)
                    .disabled(!has_log)
                    .on_click(move |_, _, cx| builds.update(cx, |builds, cx| builds.clear_log(cx))),
            )
    }

    fn zoom_control(&self, _: &App) -> Option<PanelControl> {
        Some(PanelControl::Menu)
    }

    fn inner_padding(&self, _: &App) -> bool {
        false
    }
}

impl Render for BuildPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = tokens(cx);
        let count = self.builds.read(cx).run().map(|run| run.lines.len());
        let log_width = self.log_width.clone();
        v_flex()
            .id("dove-build")
            .relative()
            .track_focus(&self.focus_handle)
            .size_full()
            .font_family(t.mono_font.clone())
            .text_size(px(12.))
            .text_color(t.text_secondary)
            .map(|this| match count {
                Some(count) => this
                    .child(
                        uniform_list(
                            "build-log",
                            count,
                            cx.processor(|this, range: Range<usize>, _, cx| {
                                range.map(|ix| this.render_line(ix, cx)).collect::<Vec<_>>()
                            }),
                        )
                        .size_full()
                        .py(px(8.))
                        .track_scroll(&self.scroll),
                    )
                    .child(
                        canvas(move |bounds, _, _| log_width.set(bounds.size.width), |_, _, _, _| {})
                            .absolute()
                            .size_full(),
                    ),
                None => this.font_family(t.ui_font.clone()).child(self.render_empty(cx)),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // `super::*` brings in `gpui::test` (through `gpui_kit::*`); these are plain tests.
    use std::prelude::rust_2024::test;

    #[test]
    fn wraps_between_words() {
        let rows = wrap("clang++ -DA -DB -c src/render/queue.cpp", 12);
        assert_eq!(rows, ["clang++ -DA", "-DB -c", "src/render/q", "ueue.cpp"].map(SharedString::new_static));
    }

    #[test]
    fn folds_the_failed_command() {
        let root = PathBuf::from(if dove_os::paths::DRIVES { r"C:\k" } else { "/k" });
        let mut run = Run::new(1, Job::Build, root);
        run.push_line("[141/388] Building CXX object src/render/CMakeFiles/render.dir/queue.cpp.o");
        run.push_line("FAILED: src/render/CMakeFiles/render.dir/queue.cpp.o ");
        run.push_line("clang++ -DKESTREL -c src/render/queue.cpp -o queue.cpp.o");
        run.push_line("src/render/queue.cpp:13:9: error: no matching member function for call to 'flush'");
        assert_eq!(run.lines.len(), 3);
        assert!(run.lines[1].command.is_some());
        run.toggle_command(1, 40);
        assert_eq!(run.lines.len(), 5);
        assert!(run.lines[3].text.starts_with("src/render/queue.cpp -o"));
        run.toggle_command(1, 40);
        assert_eq!(run.lines.len(), 3);
        assert!(run.lines[2].failure);
    }

    #[test]
    fn a_run_another_replaced_or_someone_stopped_never_finishes() {
        assert_eq!(replaced_by(Some((4, false)), 4), None, "still its own");
        assert!(replaced_by(Some((5, false)), 4).is_some(), "a task, Build on save or an agent's build took over");
        assert!(replaced_by(Some((4, true)), 4).is_some(), "stopped from elsewhere");
        assert!(replaced_by(None, 4).is_some());
    }
}
