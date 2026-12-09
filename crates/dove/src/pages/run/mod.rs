//! The Run view (frames "Dove IDE · Run tab", "Run tab · running", "· debugger",
//! "· tests, tasks and processes" and "· empty, loading and error states"):
//! the sidebar to start the project's program, run its tasks and tests and
//! see what runs in the background; in the middle, the code where the
//! debugger stopped over the bottom panel (debug console, terminal, tests,
//! output, problems); on the right, the paused program's variables, watches,
//! call stack and breakpoints, or what the running program uses.
//!
//! The program runs through [`program::Program`] (Run) or the debugger's
//! store (Debug); tasks through the build runner; tests through the test
//! store; background processes through [`background::Background`].

pub mod background;
mod centre;
pub mod give;
mod inspector;
pub mod log;
pub mod program;
mod sidebar;
pub mod stats;

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::Duration,
};

use dove_build::Job;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::component::{
    dock::{BasePanel, Panel, PanelControl, PanelEvent, PanelState},
    input::{EditorState, InputEvent, InputState, RopeExt as _},
};
use gpui_kit::*;

use crate::{
    agents::AgentSession,
    kit::{Menu, MenuEvent},
    panes::{
        PaneDeps,
        build::{self, BuildPanel, Builds},
        debug::{self as debugger, DebugStore},
        file::FilePanel,
        problems::ProblemsPanel,
        terminal::TerminalPanel,
        tests::store::{self as test_store, TestStore},
    },
    theme::tokens,
    views::ViewKind,
    workspace::Workspace,
};

use background::Background;
use program::Program;

pub const PANEL_NAME: &str = "dove.page.run";

/// The sidebar's and the inspector's widths (the window's 1440px less the
/// 1px gaps around the middle).
const SIDEBAR_WIDTH: f32 = 280.;
const INSPECTOR_WIDTH: f32 = 339.;
/// The editor's height over the bottom panel while debugging.
const EDITOR_HEIGHT: f32 = 515.;
/// The room kept under a revealed stop's line: the design shows 48 and all
/// but 3px of 49 under the paused 47, 37px to the editor group's bottom
/// (frame "Dove IDE · Run tab"); the file pane's editor ends 4px above it.
const REVEAL_BELOW: f32 = 37. - 4.;
/// The room kept under a panic's stop: its card, 4px under the line and
/// 76px tall (frame "Run tab · debugger", Paused on a panic), so the card
/// ends above the bottom panel.
const PANIC_REVEAL_BELOW: f32 = 4. + 76.;
/// How long an answer waits before it counts as stuck.
const EXPLAIN_TIMEOUT: Duration = Duration::from_secs(120);

/// The bottom panel's tabs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BottomTab {
    Console,
    Output,
    Terminal,
    Tests,
    Problems,
}

/// Whose output the Output tab shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutputSource {
    /// The program Run started.
    Program,
    /// The build runner's task (cargo build, check, test).
    Task,
    /// A background process, by key.
    Background(u64),
}

/// Which lines the program's output shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum LevelFilter {
    #[default]
    All,
    Warnings,
    Errors,
}

/// The test list's filter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TestFilter {
    #[default]
    All,
    Failed,
    /// Tests handed to agents.
    Agents,
}

/// What an AI answer is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExplainFor {
    State,
    Crash,
    Warnings,
}

/// An answer from the AI, shown in the console (or over the output).
pub(crate) struct Explain {
    pub about: ExplainFor,
    /// "Explain this state", or the follow-up question.
    pub asked: SharedString,
    /// The prompt it answered, for a follow-up.
    pub prompt: String,
    /// `None` while it thinks.
    pub answer: Option<Result<SharedString, SharedString>>,
    _task: Task<()>,
}

/// A test handed to an agent ("Give to Tester", "Fix with AI"): it shows
/// "fixing" while that task works.
pub(crate) struct Handed {
    pub project: String,
    pub id: String,
    pub session: WeakEntity<AgentSession>,
}

/// The "Give this state to an agent" popover.
pub(crate) struct Give {
    /// What it sends: the paused state, or the running program.
    pub run: bool,
    /// The task to send it to; `None`: a new task.
    pub target: Option<WeakEntity<AgentSession>>,
    pub question: Entity<InputState>,
    _subscription: Subscription,
}

/// The Run editor split in two (Split right / Split down).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Split {
    /// Under the first pane instead of beside it.
    pub down: bool,
    /// The file the second pane shows.
    pub other: usize,
}

pub struct RunPage {
    deps: PaneDeps,
    /// This page, for row handlers built while a store is read.
    pub(crate) weak: WeakEntity<RunPage>,
    focus_handle: FocusHandle,
    pub(crate) debug: Entity<DebugStore>,
    pub(crate) tests: Entity<TestStore>,
    pub(crate) program: Entity<Program>,
    pub(crate) builds: Entity<Builds>,
    pub(crate) background: Entity<Background>,
    // The middle.
    pub(crate) files: Vec<Entity<FilePanel>>,
    pub(crate) active_file: usize,
    pub(crate) console_input: Entity<InputState>,
    /// The console's input asks the AI a follow-up instead of evaluating.
    pub(crate) follow_up: bool,
    pub(crate) console_scroll: ScrollHandle,
    pub(crate) terminal: Option<Entity<TerminalPanel>>,
    pub(crate) build_log: Entity<BuildPanel>,
    pub(crate) problems: Option<Entity<ProblemsPanel>>,
    pub(crate) tab: BottomTab,
    pub(crate) output: OutputSource,
    pub(crate) level: LevelFilter,
    pub(crate) output_filter: Entity<InputState>,
    pub(crate) follow: bool,
    pub(crate) output_scroll: UniformListScrollHandle,
    pub(crate) stdin: Entity<InputState>,
    /// A finished task's (or failed build's) full log instead of its list.
    pub(crate) full_output: bool,
    pub(crate) explain: Option<Explain>,
    // The sidebar.
    pub(crate) opened: HashSet<dove_tests::tree::GroupKey>,
    pub(crate) closed: HashSet<dove_tests::tree::GroupKey>,
    pub(crate) test_filter: TestFilter,
    pub(crate) selected_test: Option<(String, String)>,
    /// The test row under the pointer, which shows its Run, Debug and Open
    /// buttons (state, not a hover style: a style can't add an element
    /// between prepaint and paint).
    pub(crate) hovered_test: Option<usize>,
    /// The commands of Build, Check and Test for the project ("cargo
    /// build"), read once.
    pub(crate) task_commands: Vec<(Job, SharedString)>,
    /// The project's other tasks: cargo clippy, cargo bench, its package
    /// scripts.
    pub(crate) more_tasks: Vec<dove_build::Plan>,
    /// Whether launch.json has a configuration, and when it was written
    /// as last read.
    pub(crate) launch_configs: std::cell::Cell<Option<(Option<std::time::SystemTime>, bool)>>,
    pub(crate) handed: Vec<Handed>,
    pub(crate) menu: Option<(Entity<Menu>, Subscription)>,
    /// The sidebar's top-left corner in the window, as last drawn: the Run
    /// menu opens at a fixed place under its header.
    pub(crate) sidebar_origin: std::rc::Rc<std::cell::Cell<Point<Pixels>>>,
    /// The editor split in two: the file in front and `other`.
    pub(crate) split: Option<Split>,
    // The inspector.
    pub(crate) closed_sections: HashSet<inspector::Section>,
    pub(crate) watch_input: Entity<InputState>,
    pub(crate) adding_watch: bool,
    /// A variable whose value is being set, by key, with its editor.
    pub(crate) setting: Option<(debugger::store::VarRow, Entity<InputState>)>,
    pub(crate) setting_subscription: Option<Subscription>,
    pub(crate) give: Option<Give>,
    /// The call stack lists its frames without source too (folded by
    /// default).
    pub(crate) all_frames: bool,
    /// The debugger had a program running at the last change.
    debug_live: bool,
    /// The debugged program runs and hasn't paused yet: the bottom panel
    /// shows the Run tabs, its log in Output (Inspector while running).
    debug_fresh: bool,
    /// The debugger's stop count when its program started.
    stops_at_live: u64,
    /// The debugged program's output, read as a log.
    pub(crate) debug_log: log::DebugLog,
    /// The variable row clicked last, by key.
    pub(crate) selected_var: Option<SharedString>,
    /// Values at the stop before this one and at this one, by row key: a
    /// value that changed shows in yellow.
    pub(crate) previous_values: HashMap<SharedString, SharedString>,
    pub(crate) current_values: HashMap<SharedString, SharedString>,
    /// The stop `current_values` belong to.
    pub(crate) values_stop: u64,
    /// A breakpoint's condition (or log message) being edited.
    pub(crate) condition: Option<(Entity<debugger::condition::ConditionEditor>, Subscription)>,
    /// The stop the editor keeps in view, until the user moves away.
    pub(crate) stop_view: Option<StopView>,
    _subscriptions: Vec<Subscription>,
    _load: Task<()>,
}

/// The stop the editor keeps in view (see `RunPage::keep_stop_in_view`).
pub(crate) struct StopView {
    line: u32,
    /// The view's scroll once the stop showed as it should: moved from
    /// there, the user scrolled.
    rest: Option<Pixels>,
    /// Scrolls asked for since it last showed.
    tries: u8,
    _watch: Subscription,
}

/// How many scrolls in a row the page asks for before it gives up.
const STOP_VIEW_TRIES: u8 = 60;

enum StopCheck {
    /// The caret left the stop, or the user scrolled.
    Left,
    /// The editor hasn't laid the stop out yet.
    Waiting,
    /// The stop shows, with the view scrolled to this.
    Shown(Pixels),
    /// The page scrolled the view.
    Moved,
}

/// How far to scroll down (up when negative) so the line at `line` (top,
/// bottom) shows inside `view` (top, bottom) with `below` under it. In a
/// view too short for both, the line itself stays in view.
fn stop_scroll(line: (f32, f32), view: (f32, f32), below: f32) -> f32 {
    if line.0 < view.0 {
        return line.0 - view.0;
    }
    let past = line.1 + below - view.1;
    if past > 0. { past.min(line.0 - view.0) } else { 0. }
}

/// A handler for an element that calls `f` on the page: what
/// `cx.listener` makes, for rows drawn while a store borrows the context.
pub(crate) fn listen<E: ?Sized>(
    page: WeakEntity<RunPage>,
    f: impl Fn(&mut RunPage, &E, &mut Window, &mut Context<RunPage>) + 'static,
) -> impl Fn(&E, &mut Window, &mut App) + 'static {
    move |event, window, cx| {
        let _ = page.update(cx, |page, cx| f(page, event, window, cx));
    }
}

impl RunPage {
    pub fn new(deps: PaneDeps, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let debug = debugger::store(cx);
        let tests = test_store::store(cx);
        let root = deps.project.read(cx).root().to_path_buf();
        let program = program::program(&root, cx);
        let builds = build::builds(cx);
        let background = background::background(cx);
        // A debug session or test run of another project goes on: the
        // stores follow this project once it ends (`follow_tests`).
        if !debug.read(cx).is_active() {
            debug.update(cx, |store, cx| store.ensure_root(&root, cx));
        }
        if !tests.read(cx).is_running() {
            tests.update(cx, |store, cx| store.ensure_root(&root, cx));
        }
        build::load_targets(root.clone(), cx);
        let build_log = cx.new(|cx| BuildPanel::new(deps.clone(), window, cx));
        let console_input = cx.new(|cx| InputState::new(window, cx).placeholder(""));
        let output_filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter output"));
        let stdin = cx.new(|cx| InputState::new(window, cx).placeholder("Send input"));
        let watch_input = cx.new(|cx| InputState::new(window, cx).placeholder("Expression to watch"));
        let subscriptions = vec![
            cx.observe(&debug, |this, _, cx| this.debug_changed(cx)),
            cx.observe(&tests, |this, _, cx| {
                this.follow_tests(cx);
                cx.notify();
            }),
            cx.observe(&program, |this, _, cx| this.program_changed(cx)),
            cx.observe(&builds, |_, _, cx| cx.notify()),
            cx.observe(&background, |_, _, cx| cx.notify()),
            {
                let problems = crate::panes::problems::store(cx);
                cx.observe(&problems, |_, _, cx| cx.notify())
            },
            cx.subscribe_in(&console_input, window, |this, input, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    let text = input.read(cx).value().to_string();
                    if text.trim().is_empty() {
                        return;
                    }
                    input.update(cx, |input, cx| input.set_value("", window, cx));
                    if this.follow_up {
                        this.follow_up = false;
                        this.ask_follow_up(text, cx);
                    } else if !debugger::driver::agent_drives(cx) {
                        // An agent's session evaluates only what the agent asks.
                        this.debug.update(cx, |store, cx| store.evaluate(text, cx));
                    }
                }
            }),
            cx.subscribe_in(&stdin, window, |this, input, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    let text = input.read(cx).value().to_string();
                    input.update(cx, |input, cx| input.set_value("", window, cx));
                    let sent = this.program.update(cx, |program, _| program.send_input(&text));
                    if let Err(message) = sent {
                        crate::workspace::notify(window, cx, crate::project::NoticeLevel::Error, message);
                    }
                }
            }),
            cx.observe(&output_filter, |_, _, cx| cx.notify()),
            cx.subscribe_in(&watch_input, window, |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    let expression = input.read(cx).value().trim().to_owned();
                    input.update(cx, |input, cx| input.set_value("", window, cx));
                    this.adding_watch = false;
                    if !expression.is_empty() {
                        this.debug.update(cx, |store, cx| store.add_watch(expression, cx));
                    }
                    cx.notify();
                }
                InputEvent::Blur if input.read(cx).value().is_empty() => {
                    this.adding_watch = false;
                    cx.notify();
                }
                InputEvent::Change => cx.notify(),
                _ => {}
            }),
        ];
        let load = Self::load_task_commands(root, cx);
        let output = if program.read(cx).is_active() { OutputSource::Program } else { OutputSource::Task };
        let mut this = Self {
            deps,
            weak: cx.weak_entity(),
            focus_handle: cx.focus_handle(),
            debug,
            tests,
            program,
            builds,
            background,
            files: Vec::new(),
            active_file: 0,
            console_input,
            follow_up: false,
            console_scroll: ScrollHandle::new(),
            terminal: None,
            build_log,
            problems: None,
            tab: BottomTab::Output,
            output,
            level: LevelFilter::All,
            output_filter,
            follow: true,
            output_scroll: UniformListScrollHandle::new(),
            stdin,
            full_output: false,
            explain: None,
            opened: HashSet::new(),
            closed: HashSet::new(),
            test_filter: TestFilter::All,
            selected_test: None,
            hovered_test: None,
            task_commands: Vec::new(),
            more_tasks: Vec::new(),
            launch_configs: Default::default(),
            handed: Vec::new(),
            menu: None,
            sidebar_origin: Default::default(),
            split: None,
            closed_sections: HashSet::new(),
            watch_input,
            adding_watch: false,
            setting: None,
            setting_subscription: None,
            give: None,
            all_frames: false,
            debug_live: false,
            debug_fresh: false,
            stops_at_live: 0,
            debug_log: log::DebugLog::default(),
            selected_var: None,
            previous_values: HashMap::new(),
            current_values: HashMap::new(),
            values_stop: 0,
            condition: None,
            stop_view: None,
            _subscriptions: subscriptions,
            _load: load,
        };
        this.debug_changed(cx);
        this
    }

    pub(crate) fn root(&self, cx: &App) -> PathBuf {
        self.deps.project.read(cx).root().to_path_buf()
    }

    /// This page's project became the one shown: the app's debugger and
    /// test list, which serve one project at a time, follow it (a debug
    /// session or test run of another project is left to end first).
    pub(crate) fn project_shown(&mut self, cx: &mut Context<Self>) {
        let root = self.root(cx);
        if !self.debugging(cx) {
            self.debug.update(cx, |store, cx| store.ensure_root(&root, cx));
        }
        self.follow_tests(cx);
    }

    /// The test list is another project's and runs nothing now, while this
    /// page's project is the one shown: list this project's tests.
    fn follow_tests(&mut self, cx: &mut Context<Self>) {
        let root = self.root(cx);
        let shown = cx.try_global::<PaneDeps>().is_some_and(|deps| deps.project == self.deps.project);
        let store = self.tests.read(cx);
        if shown && !store.is_running() && store.root() != Some(root.as_path()) {
            self.tests.update(cx, |store, cx| store.ensure_root(&root, cx));
        }
    }

    /// Whether the test list is this page's project's.
    pub(crate) fn tests_are_ours(&self, cx: &App) -> bool {
        self.tests.read(cx).root() == Some(self.root(cx).as_path())
    }

    pub(crate) fn workspace(&self) -> WeakEntity<Workspace> {
        self.deps.workspace.clone()
    }

    /// Read what Build, Check and Test run for the project ("cargo build"),
    /// and the other tasks it has (cargo clippy, package scripts).
    /// `cargo clippy` checks everything `cargo check` does, so when it is
    /// there it takes Check's row; a Check that runs the build (CMake, make,
    /// ninja) has none.
    fn load_task_commands(root: PathBuf, cx: &mut Context<Self>) -> Task<()> {
        let read = cx.background_executor().spawn(async move {
            let Some(project) = dove_build::detect(&root) else { return (Vec::new(), Vec::new()) };
            let more = project.more_tasks();
            let clippy = more.iter().any(|plan| plan.command == "cargo clippy");
            let jobs = distinct_jobs(
                [Job::Build, Job::Test, Job::Check]
                    .into_iter()
                    .filter(|job| !(clippy && *job == Job::Check))
                    .filter_map(|job| project.plan(job).ok().map(|plan| (job, SharedString::from(plan.command)))),
            );
            (jobs, more)
        });
        cx.spawn(async move |this, cx| {
            let (commands, more) = read.await;
            let _ = this.update(cx, |this, cx| {
                this.task_commands = commands;
                this.more_tasks = more;
                cx.notify();
            });
        })
    }

    /// Run task `ix` of [`Self::more_tasks`].
    pub(crate) fn run_more_task(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(plan) = self.more_tasks.get(ix).cloned() else { return };
        let root = self.root(cx);
        build::start_task(plan, root, cx);
        self.show_output(OutputSource::Task, window, cx);
    }

    /// The debugger changed: follow its stops into the editor, read its
    /// program's output, show that output while the program runs and the
    /// console once it pauses (the build's output shows until it starts),
    /// and the output again once it ends.
    fn debug_changed(&mut self, cx: &mut Context<Self>) {
        let store = self.debug.read(cx);
        let debugging = store.is_active();
        let live = store.live().is_some();
        let paused = store.live().is_some_and(|live| live.is_paused());
        let started = live && !self.debug_live;
        if started {
            self.stops_at_live = store.stops();
            self.debug_log.clear();
        }
        let pushed = store.console_pushed();
        let added = self.debug_log.behind(pushed) && {
            let now = chrono::Local::now().format("%H:%M:%S%.3f").to_string();
            let console = store.console().iter().map(|line| {
                let output = match line.kind {
                    debugger::store::LineKind::Stdout => Some(false),
                    debugger::store::LineKind::Stderr => Some(true),
                    _ => None,
                };
                (output, line.text.as_ref())
            });
            self.debug_log.read(pushed, console, &now)
        };
        let fresh = live && !paused && store.stops() == self.stops_at_live;
        if started && fresh {
            self.tab = BottomTab::Output;
            self.output = OutputSource::Program;
        } else if (started || (self.debug_fresh && !fresh) || self.tab == BottomTab::Problems) && debugging && !fresh {
            self.tab = BottomTab::Console;
        }
        self.debug_live = live;
        self.debug_fresh = fresh;
        if !debugging && self.tab == BottomTab::Console {
            self.tab = BottomTab::Output;
        }
        if added && self.follow && self.shows_debug_log(cx) {
            let count = self.visible_line_count(self.debug_log.lines(), cx);
            if count > 0 {
                self.output_scroll.scroll_to_item(count - 1, ScrollStrategy::Bottom);
            }
        }
        cx.notify();
    }

    fn program_changed(&mut self, cx: &mut Context<Self>) {
        if self.follow && self.output == OutputSource::Program {
            let count = self.visible_line_count(self.program.read(cx).lines(), cx);
            if count > 0 {
                self.output_scroll.scroll_to_item(count - 1, ScrollStrategy::Bottom);
            }
        }
        cx.notify();
    }

    /// Whether the debugger has a session on its way or live.
    pub(crate) fn debugging(&self, cx: &App) -> bool {
        self.debug.read(cx).is_active()
    }

    /// The tabs of the bottom panel, in order: the debugger's once its
    /// program paused, else Run's.
    pub(crate) fn tabs(&self, cx: &App) -> Vec<BottomTab> {
        if self.debugging(cx) && !self.debug_fresh {
            vec![BottomTab::Console, BottomTab::Terminal, BottomTab::Tests, BottomTab::Output]
        } else {
            vec![BottomTab::Output, BottomTab::Terminal, BottomTab::Tests, BottomTab::Problems]
        }
    }

    pub(crate) fn show_tab(&mut self, tab: BottomTab, window: &mut Window, cx: &mut Context<Self>) {
        self.tab = tab;
        match tab {
            BottomTab::Terminal if self.terminal.is_none() => {
                let root = self.root(cx);
                let deps = self.deps.clone();
                self.terminal = Some(cx.new(|cx| TerminalPanel::new(deps, root, window, cx)));
            }
            BottomTab::Problems if self.problems.is_none() => {
                let deps = self.deps.clone();
                self.problems = Some(cx.new(|cx| ProblemsPanel::new(deps, window, cx)));
            }
            _ => {}
        }
        cx.notify();
    }

    pub(crate) fn show_output(&mut self, source: OutputSource, window: &mut Window, cx: &mut Context<Self>) {
        self.output = source;
        self.full_output = false;
        self.show_tab(BottomTab::Output, window, cx);
    }

    // Starting things.

    /// Run: build the selected target and run it (Ctrl+F5).
    pub fn run_program(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let root = self.root(cx);
        self.program.update(cx, |program, cx| program.start(root, cx));
        self.show_program(window, cx);
    }

    /// Run a program of launch.json without the debugger (the Run menu).
    pub(crate) fn run_config(&mut self, config: dove_dap::LaunchConfig, window: &mut Window, cx: &mut Context<Self>) {
        let root = self.root(cx);
        self.program.update(cx, |program, cx| program.start_config(root, config, cx));
        self.show_program(window, cx);
    }

    /// The program just started: its output, and input to send it.
    fn show_program(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.explain = None;
        let name = centre::program_name(self.program.read(cx));
        self.stdin.update(cx, |input, cx| input.set_placeholder(format!("Send input to {name}"), window, cx));
        self.show_output(OutputSource::Program, window, cx);
    }

    /// Debug: start debugging what Run runs (F5).
    pub fn debug_program(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.explain = None;
        window.dispatch_action(Box::new(debugger::StartDebugging), cx);
        self.show_tab(BottomTab::Console, window, cx);
    }

    /// Run one of the project's tasks.
    pub(crate) fn run_task(&mut self, job: Job, window: &mut Window, cx: &mut Context<Self>) {
        let root = self.root(cx);
        if job == Job::Test {
            // Tests run through the test store, so the list fills in; asked
            // here, they are this project's.
            let listed = self.tests.update(cx, |store, cx| {
                store.ensure_root(&root, cx);
                store.is_detecting() || !store.projects.is_empty()
            });
            if listed {
                self.tests.update(cx, |store, cx| store.run(test_store::Request::All, cx));
                self.show_tab(BottomTab::Tests, window, cx);
                return;
            }
            // No runner found tests (a CMake project with no build folder
            // yet): the build system's own test command runs as a task.
            // Once it has configured the project, the list fills in.
        }
        build::start(job, root, cx);
        self.show_output(OutputSource::Task, window, cx);
    }

    /// Open `path` at `line` in the page's editor (a tab per file).
    pub fn open_file(&mut self, path: PathBuf, line: u32, col: u32, window: &mut Window, cx: &mut Context<Self>) {
        self.open_at(path, line, col, true, window, cx);
    }

    /// [`Self::open_file`]; without `focus` the editor isn't focused (and
    /// gives the focus to the page if it had it), so no caret draws on a
    /// debugger's stop, as the design shows it.
    fn open_at(&mut self, path: PathBuf, line: u32, col: u32, focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        let key = debugger::model::path_key(&path);
        let ix = match self.files.iter().position(|file| debugger::model::path_key(file.read(cx).path()) == key) {
            Some(ix) => ix,
            None => {
                let deps = self.deps.clone();
                // A frame's file outside the project (a library's) is read,
                // not edited.
                let outside = !debugger::model::in_project(&self.root(cx), &path);
                let file = cx.new(|cx| FilePanel::new(deps, path, false, window, cx));
                if outside {
                    let editor = file.read(cx).editor().clone();
                    editor.update(cx, |editor, cx| editor.set_readonly(true, cx));
                }
                self.files.push(file);
                self.files.len() - 1
            }
        };
        self.active_file = ix;
        if line > 0 {
            let file = self.files[ix].clone();
            if focus {
                file.update(cx, |file, cx| file.goto(line, col.max(1), window, cx));
            } else {
                if file.read(cx).editor().read(cx).focus_handle(cx).is_focused(window) {
                    self.focus_handle.focus(window, cx);
                }
                file.update(cx, |file, cx| file.show_line(line, col.max(1), window, cx));
            }
            self.keep_stop_in_view(&file, line, window, cx);
        }
        cx.notify();
    }

    /// Show the stop at `line` of `file` with [`REVEAL_BELOW`] under it (a
    /// panic's: [`PANIC_REVEAL_BELOW`]). The editor scrolls a moved caret
    /// only just into view (the stop
    /// would sit on its last line), and what it draws above the stop later
    /// (an agent's change band) pushes the stop down again: so after each of
    /// the editor's frames the page scrolls it back, until the caret leaves
    /// the stop or the user scrolls.
    fn keep_stop_in_view(&mut self, file: &Entity<FilePanel>, line: u32, window: &mut Window, cx: &mut Context<Self>) {
        let editor = file.read(cx).editor().clone();
        let watch = cx.observe_in(&editor, window, move |this, editor, window, _| {
            let page = this.weak.clone();
            window.on_next_frame(move |_, cx| {
                let _ = page.update(cx, |this, cx| this.check_stop_view(&editor, cx));
            });
        });
        self.stop_view = Some(StopView { line, rest: None, tries: 0, _watch: watch });
    }

    fn check_stop_view(&mut self, editor: &Entity<EditorState>, cx: &mut Context<Self>) {
        let Some(view) = self.stop_view.as_ref() else { return };
        let row = view.line.saturating_sub(1);
        let rest = view.rest;
        let panicked = debugger::store(cx).read(cx).live().is_some_and(|live| live.panic().is_some());
        let below = if panicked { PANIC_REVEAL_BELOW } else { REVEAL_BELOW };
        let outcome = editor.update(cx, |editor, cx| {
            if editor.cursor_position().line != row {
                return StopCheck::Left;
            }
            let offset = editor.scroll_offset();
            // Only the user moves a view that was where it should be (what
            // the editor draws above the stop moves the text, not the view).
            if rest.is_some_and(|rest| (rest - offset.y).abs() >= px(0.5)) {
                return StopCheck::Left;
            }
            let text = editor.text();
            let start = text.line_start_offset(row as usize);
            let Some(line) = editor.range_to_bounds(&(start..start)) else { return StopCheck::Waiting };
            let shown = editor.input_bounds();
            let delta = stop_scroll(
                (f32::from(line.top()), f32::from(line.bottom())),
                (f32::from(shown.top()), f32::from(shown.bottom())),
                below,
            );
            if delta.abs() < 0.5 {
                return StopCheck::Shown(offset.y);
            }
            editor.set_scroll_offset(point(offset.x, offset.y - px(delta)), cx);
            StopCheck::Moved
        });
        match outcome {
            StopCheck::Left => self.stop_view = None,
            StopCheck::Waiting => {}
            StopCheck::Shown(y) => {
                if let Some(view) = self.stop_view.as_mut() {
                    view.rest = Some(y);
                    view.tries = 0;
                }
            }
            StopCheck::Moved => {
                if let Some(view) = self.stop_view.as_mut() {
                    view.rest = None;
                    view.tries += 1;
                    // At the end of the file the editor can't scroll that
                    // far: stop asking.
                    if view.tries > STOP_VIEW_TRIES {
                        self.stop_view = None;
                    }
                }
            }
        }
    }

    /// Open `path` at `line` in the code view (links in output and lists).
    pub(crate) fn open_in_code(&self, path: PathBuf, line: u32, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.workspace();
        window.defer(cx, move |window, cx| {
            let _ = workspace.update(cx, |workspace, cx| workspace.open_file_at(path, line, 1, window, cx));
        });
    }

    pub(crate) fn close_file(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.files.len() {
            self.files.remove(ix);
            if ix < self.active_file || self.active_file >= self.files.len() {
                self.active_file = self.active_file.saturating_sub(1);
            }
            // A split ends with either of its files.
            if self.split.is_some_and(|split| split.other == ix || self.files.len() < 2) {
                self.split = None;
            } else if let Some(split) = self.split.as_mut()
                && ix < split.other
            {
                split.other -= 1;
            }
            cx.notify();
        }
    }

    /// Show a menu at `position` (window coordinates).
    pub(crate) fn open_menu(&mut self, items: Vec<crate::kit::MenuItem>, position: Point<Pixels>, width: f32, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu_at(items, position, Anchor::TopLeft, width, window, cx);
    }

    /// A menu whose `anchor` corner is at `position`.
    pub(crate) fn open_menu_at(&mut self, items: Vec<crate::kit::MenuItem>, position: Point<Pixels>, anchor: Anchor, width: f32, window: &mut Window, cx: &mut Context<Self>) {
        let menu = cx.new(|cx| Menu::new(items, position, anchor, window, cx).width(width));
        let subscription = cx.subscribe(&menu, |this, _, event: &MenuEvent, cx| {
            if matches!(event, MenuEvent::Dismissed) {
                this.menu = None;
                cx.notify();
            }
        });
        // The press that opened it reaches the page after the row, and
        // focusing the page there would leave the menu deaf to its keys.
        let focus = menu.read(cx).focus_handle(cx);
        window.defer(cx, move |window, cx| focus.focus(window, cx));
        self.menu = Some((menu, subscription));
        cx.notify();
    }

    /// Close what floats over the page (a menu, the give popover, the watch
    /// being added, a value being set, a breakpoint's editor).
    fn dismiss_floating(&mut self, cx: &mut Context<Self>) {
        let closed = self.menu.take().is_some()
            | self.give.take().is_some()
            | std::mem::take(&mut self.adding_watch)
            | self.setting.take().is_some()
            | self.condition.take().is_some();
        if closed {
            cx.notify();
        }
    }

    // The AI.

    /// Ask the AI `prompt` and show its answer in the console (or over the
    /// output), titled `asked`.
    pub(crate) fn explain(&mut self, about: ExplainFor, asked: SharedString, prompt: String, cx: &mut Context<Self>) {
        let question = prompt.clone();
        let answer = cx.background_executor().spawn(async move {
            dove_agents::native::complete("runner", give::EXPLAIN_SYSTEM, &question).map_err(|err| format!("{err:#}"))
        });
        let timeout = cx.background_executor().timer(EXPLAIN_TIMEOUT);
        let task = cx.spawn(async move |this, cx| {
            let answer = futures_select(answer, timeout).await;
            let _ = this.update(cx, |this, cx| {
                if let Some(explain) = this.explain.as_mut() {
                    explain.answer = Some(match answer {
                        Some(Ok(text)) => Ok(text.trim().to_owned().into()),
                        Some(Err(err)) => Err(err.into()),
                        None => Err("No answer after two minutes. Try again.".into()),
                    });
                    cx.notify();
                }
            });
        });
        self.explain = Some(Explain {
            about,
            asked,
            prompt,
            answer: None,
            _task: task,
        });
        cx.notify();
    }

    /// "Explain this state".
    pub(crate) fn explain_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(paused) = self.paused_snapshot(cx) else { return };
        self.show_tab(BottomTab::Console, window, cx);
        let prompt = give::explain_paused(&paused, None);
        self.explain(ExplainFor::State, "Explain this state".into(), prompt, cx);
    }

    /// "Explain" on the panic card.
    pub(crate) fn explain_panic(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(paused) = self.paused_snapshot(cx) else { return };
        self.show_tab(BottomTab::Console, window, cx);
        let question = "Why did it panic here, in plain words, and what should change?";
        let prompt = give::explain_paused(&paused, Some(question));
        self.explain(ExplainFor::State, "Explain the panic".into(), prompt, cx);
    }

    /// "Fix with AI" on the panic card: the paused panic goes to the task
    /// with a Worker (or a new one).
    pub(crate) fn fix_panic(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(paused) = self.paused_snapshot(cx) else { return };
        let prompt = give::give_paused(&paused, "Fix the cause of this panic in the project's code, then say what you changed.");
        let target = centre::working_task(crate::kit::Role::Worker, cx);
        self.hand_to_agent(prompt, target, Vec::new(), window, cx);
    }

    fn ask_follow_up(&mut self, question: String, cx: &mut Context<Self>) {
        let Some(previous) = self.explain.as_ref() else { return };
        let mut prompt = previous.prompt.clone();
        if let Some(Ok(answer)) = &previous.answer {
            prompt.push_str(&format!("\n\nYou answered: {answer}"));
        }
        prompt.push_str(&format!("\n\nThe programmer asks next: {question}"));
        let about = previous.about;
        self.explain(about, question.into(), prompt, cx);
    }

    pub(crate) fn paused_snapshot(&self, cx: &App) -> Option<give::Paused> {
        let root = self.root(cx);
        let label = program::run_label(cx).map(|label| label.to_string()).unwrap_or_else(|| "the program".to_owned());
        give::Paused::read(self.debug.read(cx), &label, &root)
    }

    /// Send `prompt` to the task `target`, or to a new one; tests named by
    /// `tests` show "fixing" while it works.
    pub(crate) fn hand_to_agent(
        &mut self,
        prompt: String,
        target: Option<WeakEntity<AgentSession>>,
        tests: Vec<(String, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session = match target.and_then(|target| target.upgrade()) {
            Some(session) => {
                session.update(cx, |session, cx| session.prompt(prompt, Vec::new(), cx));
                Some(session)
            }
            None => {
                let workspace = self.workspace();
                let started = workspace.update(cx, |workspace, cx| {
                    let before = crate::agents::AgentStore::read_global(cx).sessions().len();
                    workspace.ask_agent(prompt, window, cx);
                    let sessions = crate::agents::AgentStore::read_global(cx).sessions();
                    (sessions.len() > before).then(|| sessions.last().cloned()).flatten()
                });
                started.ok().flatten()
            }
        };
        if let Some(session) = session {
            let weak = session.downgrade();
            self._subscriptions.push(cx.observe(&session, |_, _, cx| cx.notify()));
            for (project, id) in tests {
                self.handed.retain(|handed| !(handed.project == project && handed.id == id));
                self.handed.push(Handed {
                    project,
                    id,
                    session: weak.clone(),
                });
            }
        }
        cx.notify();
    }

    /// Whether test `id` of `project` is with an agent that still works.
    pub(crate) fn fixing(&self, project: &str, id: &str, cx: &App) -> bool {
        self.handed.iter().any(|handed| {
            handed.project == project
                && handed.id == id
                && handed.session.upgrade().is_some_and(|session| session.read(cx).is_working())
        })
    }
}

/// The first of `a` (an answer) and `b` (a timer) to finish: `Some` with
/// the answer, or `None` when the timer won.
async fn futures_select<T: 'static>(a: Task<T>, b: Task<()>) -> Option<T> {
    use smol::future::FutureExt as _;
    async { Some(a.await) }.or(async {
        b.await;
        None
    })
    .await
}

/// Reveal a stop at `path`:`line` in the Run view when it is the view in
/// front; `false` when it isn't (the code view shows it then).
pub fn reveal(workspace: &Workspace, path: &Path, line: u32, col: u32, reload: bool, window: &mut Window, cx: &mut App) -> bool {
    if workspace.shown_view() != ViewKind::Run {
        return false;
    }
    let Some(page) = workspace.run_page(cx) else {
        return false;
    };
    let path = path.to_path_buf();
    page.update(cx, |page, cx| {
        if reload
            && let Some(file) = page.files.iter().find(|file| debugger::model::path_key(file.read(cx).path()) == debugger::model::path_key(&path))
        {
            file.update(cx, |file, cx| file.reload(window, cx));
        }
        page.open_at(path, line, col, false, window, cx)
    });
    true
}

/// The status bar's word on a live debug session: "Debugging dove ·
/// paused" ("Tester is debugging · paused" while an agent drives it), and
/// whether it is paused (the design shows that in yellow, in the caret's
/// place).
pub fn debug_status(cx: &App) -> Option<(SharedString, bool)> {
    let store = debugger::store::read(cx)?;
    let live = store.live()?;
    let paused = live.is_paused();
    let agent = debugger::driver::agent(store, cx).filter(|agent| !agent.taken).map(|agent| agent.name);
    // The session's own program: Run's target follows the project shown.
    Some((debug_words(agent.as_deref(), &live.config.name, paused).into(), paused))
}

/// "Debugging dove", "Tester is debugging", and " · paused" after either.
fn debug_words(agent: Option<&str>, program: &str, paused: bool) -> String {
    let words = match agent {
        Some(agent) => format!("{agent} is debugging"),
        None => format!("Debugging {program}"),
    };
    if paused { format!("{words} \u{b7} paused") } else { words }
}

/// Run (Ctrl+F5) from anywhere: the Run view shows the program.
pub fn run_from_anywhere(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    workspace.show_run_view(window, cx);
    if let Some(page) = workspace.run_page(cx) {
        page.update(cx, |page, cx| page.run_program(window, cx));
    }
}

/// The panic card's Explain and Fix with AI (the debugger draws it in the
/// code, in either view): the Run view comes to the front and answers in
/// its console, or hands the paused panic to a Worker.
pub fn panic_action(fix: bool, window: &mut Window, cx: &mut App) {
    window.dispatch_action(Box::new(crate::actions::ShowRunView), cx);
    window.defer(cx, move |window, cx| {
        // The project shown: the one whose Run view just came to the front.
        let Some(workspace) = cx.try_global::<PaneDeps>().and_then(|deps| deps.workspace.upgrade()) else { return };
        let Some(page) = workspace.read(cx).run_page(cx) else { return };
        page.update(cx, |page, cx| {
            if fix {
                page.fix_panic(window, cx);
            } else {
                page.explain_panic(window, cx);
            }
        });
    });
}

impl EventEmitter<PanelEvent> for RunPage {}

impl Focusable for RunPage {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for RunPage {
    fn panel_name(&self) -> &'static str {
        PANEL_NAME
    }

    fn dump(&self, _: &App) -> PanelState {
        PanelState::new(PANEL_NAME)
    }
}

impl Panel for RunPage {
    fn tab_name(&self, _: &App) -> Option<SharedString> {
        Some("Run".into())
    }

    fn title(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        "Run"
    }

    fn zoom_control(&self, _: &App) -> Option<PanelControl> {
        None
    }
}

impl Render for RunPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = tokens(cx);
        let sidebar = self.render_sidebar(window, cx);
        let centre = self.render_centre(window, cx);
        let inspector = self.render_inspector(window, cx);
        div()
            .id("run-page")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                // Esc closes what floats over the page and never leaves the
                // view: in the editor, the console or a field, Esc is theirs.
                if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                    this.dismiss_floating(cx);
                    cx.stop_propagation();
                }
            }))
            .size_full()
            .flex()
            .gap(px(1.))
            .bg(t.hairline)
            .child(div().flex_none().w(px(SIDEBAR_WIDTH)).h_full().child(sidebar))
            .child(div().flex_1().min_w_0().h_full().child(centre))
            .when_some(inspector, |this, inspector| {
                this.child(div().flex_none().w(px(INSPECTOR_WIDTH)).h_full().child(inspector))
            })
            .when_some(self.menu.as_ref(), |this, (menu, _)| this.child(crate::kit::menu_overlay(menu, cx)))
    }
}

/// Build, Test and Check's rows, one per command: the first job running a
/// command keeps it.
fn distinct_jobs(jobs: impl IntoIterator<Item = (Job, SharedString)>) -> Vec<(Job, SharedString)> {
    let mut rows: Vec<(Job, SharedString)> = Vec::new();
    for (job, command) in jobs {
        if !rows.iter().any(|(_, shown)| *shown == command) {
            rows.push((job, command));
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::rust_2024::test;

    #[test]
    fn the_status_bar_says_who_debugs() {
        assert_eq!(debug_words(Some("Tester"), "dove", true), "Tester is debugging \u{b7} paused");
        assert_eq!(debug_words(Some("Tester"), "dove", false), "Tester is debugging");
        assert_eq!(debug_words(None, "dove", true), "Debugging dove \u{b7} paused");
    }

    #[test]
    fn a_stop_shows_with_lines_under_it() {
        // The view runs 100..500, lines are 20 high, two lines under.
        let view = (100., 500.);
        // On the view's last line: up by the two lines.
        assert_eq!(stop_scroll((480., 500.), view, 40.), 40.);
        // Below the view (an agent's band pushed it down): up to there.
        assert_eq!(stop_scroll((600., 620.), view, 40.), 160.);
        // Already with room under it: stays.
        assert_eq!(stop_scroll((300., 320.), view, 40.), 0.);
        assert_eq!(stop_scroll((440., 460.), view, 40.), 0.);
        // Above the view: down to its first line.
        assert_eq!(stop_scroll((60., 80.), view, 40.), -40.);
        // A view a line and a half high keeps the line itself.
        assert_eq!(stop_scroll((120., 140.), (100., 130.), 40.), 20.);
    }

    /// CMake's Check is its build: the row shows once, as Build.
    #[test]
    fn a_check_that_is_the_build_is_listed_once() {
        let rows = |jobs: &[(Job, &'static str)]| distinct_jobs(jobs.iter().map(|(job, command)| (*job, SharedString::new_static(command))));
        let cmake = [(Job::Build, "cmake --build build -j 24"), (Job::Test, "ctest --test-dir build"), (Job::Check, "cmake --build build -j 24")];
        assert_eq!(rows(&cmake), [(Job::Build, SharedString::from("cmake --build build -j 24")), (Job::Test, SharedString::from("ctest --test-dir build"))]);
        let cargo = [(Job::Build, "cargo build"), (Job::Test, "cargo test"), (Job::Check, "cargo check")];
        assert_eq!(rows(&cargo).len(), 3);
    }

    /// A paused session of cpp-cmake's `dirsize` keeps its name while
    /// rust-cli (Run's target `wc2`) shows.
    #[test]
    fn a_debug_session_keeps_its_programs_name() {
        let title = |name: &str, label: Option<&str>| program::session_title(name, label).to_string();
        assert_eq!(title("dirsize", Some("wc2 · debug build")), "dirsize");
        assert_eq!(title("dirsize", Some("dirsize · debug build")), "dirsize · debug build");
        assert_eq!(title("dirsize", None), "dirsize");
    }
}
