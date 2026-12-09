//! The Agents view (frames "Dove IDE · Agents tab" and "· task open"):
//! every task of the project on a board by what it needs. Needs you,
//! Working, Ready to review and Done today, each card with what its
//! agents do and the decisions it waits on, answered on the card. A card
//! opens its task in a column on the right (the agents panel's task view);
//! the composer at the bottom starts a new one.

mod board;
mod card;
mod view;
mod history;
mod notice;
mod popups;
mod states;

pub use history::{cut_off_chats, reopen_cut_off};

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use dove_agents::{Approval, Item, ToolKind, ToolStatus};
use gpui_kit::component::dock::{BasePanel, Panel, PanelControl, PanelEvent, PanelState};
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::{
    agents::{AgentSession, AgentStore},
    chrome::confirm::Confirm,
    kit::Role,
    panes::{
        PaneDeps,
        agents_panel::{Host, NewTask, NewTaskEvent, TaskView},
    },
    project::NoticeLevel,
    tasks::{self, AgentLine, Answer, Column, TaskSummary},
    theme::tokens,
    workspace::{Workspace, notify},
};

pub use history::Past;
pub use notice::{needs_you_notice, open_past, open_task};

use board::{Ask, Day, Dir};

pub const PANEL_NAME: &str = "dove.page.agents";

/// How long a card that just left Needs you keeps its green outline.
const ALLOWED_FOR: Duration = Duration::from_secs(4);
/// How often ages ("12m") and countdowns redraw.
const TICK: Duration = Duration::from_secs(20);
/// How long the keyboard hints stay after the first arrow key.
const HINTS_FOR: Duration = Duration::from_secs(8);
/// The width of the task column ("Agents · task open").
const TASK_WIDTH: f32 = 344.;

/// One popover of the board; one is open at a time.
#[derive(Clone)]
enum Popup {
    /// ⋯ on a card that is not done.
    CardMenu { session: Entity<AgentSession>, anchor: Point<Pixels> },
    /// ⋯ on a done card.
    DoneMenu { session: Entity<AgentSession>, anchor: Point<Pixels> },
    /// ⋯ on a task that ran before (its chat, not open).
    PastMenu { past: history::Past, anchor: Point<Pixels> },
    /// An agent's row hovered.
    Agent { session: Entity<AgentSession>, agent: Arc<str>, row: usize, anchor: Point<Pixels> },
    /// See files: what a request touches.
    Files { session: Entity<AgentSession>, request: Arc<str>, files: Vec<FileRow>, anchor: Point<Pixels> },
    /// Compact: what compacting keeps and frees.
    Compact { session: Entity<AgentSession>, anchor: Point<Pixels> },
    /// Clear: hiding today's done tasks.
    Clear { count: usize, anchor: Point<Pixels> },
}

/// A file a request names, for See files.
#[derive(Clone)]
struct FileRow {
    path: PathBuf,
    /// Its size on disk, when it exists.
    bytes: Option<u64>,
}

/// After Deny: the optional reason, sent to the agent that asked.
struct Denied {
    who: SharedString,
    input: Entity<TextareaState>,
    _events: Subscription,
}

/// The open task: its column on the right.
struct OpenTask {
    session: Entity<AgentSession>,
    view: Entity<TaskView>,
}

pub struct AgentsPage {
    deps: PaneDeps,
    focus_handle: FocusHandle,
    search: Entity<InputState>,
    query: SharedString,
    new_task: Entity<NewTask>,
    open: Option<OpenTask>,
    /// The card the arrow keys are on (and Enter opens, Ctrl+Enter allows).
    selected: Option<EntityId>,
    /// The keys moved the choice: the chosen card is ringed. A task just
    /// started is chosen without a ring.
    keyboard: bool,
    /// When the keyboard hints showed; they show once.
    hints: Option<Instant>,
    hovered: Option<EntityId>,
    /// The pointer is over the open popover (an agent's stays open while
    /// it is).
    over_popup: bool,
    popup: Option<Popup>,
    /// Done tasks taken off the board (Clear, Remove from board); they stay
    /// in search.
    cleared: HashSet<EntityId>,
    show_earlier: bool,
    /// The column a narrow window shows (`crate::narrow`), once picked.
    narrow_column: Option<Column>,
    /// The composer opened by "New task" (a narrow window, or beside an
    /// open task): it shows over the board until a task starts or Esc.
    composing: bool,
    /// Tasks to start from in a project with none ("Add tests for …").
    ideas: Vec<SharedString>,
    denied: HashMap<EntityId, Denied>,
    /// Tasks allowed on their card, and when: their card is outlined green.
    allowed: HashMap<EntityId, Instant>,
    renaming: Option<(EntityId, Entity<InputState>, Subscription)>,
    /// The Flows page the header's Tasks | Flows switch shows instead of
    /// the board (made the first time it shows).
    flows: Option<Entity<crate::pages::flows::FlowsPage>>,
    /// The task the composer carries into the next one it starts, and
    /// whether that one branches off it (else it follows it up).
    carry: Option<(SharedString, bool)>,
    observed: HashMap<EntityId, Subscription>,
    /// The project's tasks that ran before (its chats in `dove.db`), newest
    /// first; open ones included (the board skips them).
    past: Vec<history::Past>,
    /// Every chat's creation and last change, by id: an open task's age
    /// and day.
    chat_times: HashMap<Arc<str>, history::Times>,
    /// The chats were read once: until then the board is loading.
    past_read: bool,
    past_load: Option<Task<()>>,
    /// Drawn since the last tick: the page shows, and its chats are read
    /// again (a hidden page reads none).
    drawn: bool,
    hovered_past: Option<Arc<str>>,
    /// Past tasks taken off the board (Clear).
    cleared_past: HashSet<Arc<str>>,
    _subscriptions: Vec<Subscription>,
    _ticker: Task<()>,
}

impl AgentsPage {
    pub fn new(deps: PaneDeps, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search tasks"));
        let new_task = cx.new(|cx| {
            let mut new_task = NewTask::new(deps.project.clone(), window, cx);
            new_task.show_flow_chip(cx);
            new_task
        });
        let store = AgentStore::global(cx);
        let background = crate::pages::run::background::background(cx);
        let subscriptions = vec![
            cx.subscribe(&search, |this, input, event: &InputEvent, cx| match event {
                InputEvent::Change => {
                    this.query = input.read(cx).value();
                    this.selected = None;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.open_first_match(cx),
                _ => {}
            }),
            cx.subscribe_in(&new_task, window, |this, _, event: &NewTaskEvent, window, cx| match event {
                // The new card shows in Working, chosen (Enter opens it to
                // watch the plan form), unringed until the keys move.
                NewTaskEvent::Started(session) => {
                    this.selected = Some(session.entity_id());
                    this.keyboard = false;
                    this.carry = None;
                    this.composing = false;
                    this.focus_handle.focus(window, cx);
                    cx.notify();
                }
                // `/resume` in the box: the chat history, over the agents
                // panel.
                NewTaskEvent::Resume(query) => crate::panes::agents_panel::resume(query.clone(), false, window, cx),
                NewTaskEvent::ResumePick => crate::panes::agents_panel::resume(None, true, window, cx),
            }),
            cx.observe(&store, |this, _, cx| {
                this.observe_sessions(cx);
                if this.drawn {
                    this.read_past(cx);
                }
                cx.notify();
            }),
            // A finished card's "1 server still running" follows its servers.
            cx.subscribe(&background, |_, _, _: &crate::pages::run::background::ServersChanged, cx| cx.notify()),
        ];
        let ticker = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                // Hidden since the last tick: nothing to redraw or read; the
                // next draw reads the chats.
                if this.update(cx, |this, cx| {
                    if std::mem::take(&mut this.drawn) {
                        cx.notify();
                    }
                }).is_err() {
                    break;
                }
            }
        });
        let mut page = Self {
            deps,
            focus_handle: cx.focus_handle(),
            search,
            query: SharedString::default(),
            new_task,
            open: None,
            selected: None,
            keyboard: false,
            hints: None,
            hovered: None,
            over_popup: false,
            popup: None,
            cleared: HashSet::new(),
            show_earlier: false,
            narrow_column: None,
            composing: false,
            ideas: Vec::new(),
            denied: HashMap::new(),
            allowed: HashMap::new(),
            renaming: None,
            flows: None,
            carry: None,
            observed: HashMap::new(),
            past: Vec::new(),
            chat_times: HashMap::new(),
            past_read: false,
            past_load: None,
            drawn: false,
            hovered_past: None,
            cleared_past: HashSet::new(),
            _subscriptions: subscriptions,
            _ticker: ticker,
        };
        page.observe_sessions(cx);
        page.read_past(cx);
        page.find_ideas(cx);
        page
    }

    /// Read the project's chats again, off the UI thread (one read at a
    /// time; a chat that didn't change isn't read again).
    fn read_past(&mut self, cx: &mut Context<Self>) {
        if self.past_load.is_some() {
            return;
        }
        let root = self.deps.project.read(cx).root().to_path_buf();
        if root.as_os_str().is_empty() {
            self.past_read = true;
            return;
        }
        let known = self.past.clone();
        let read = cx.background_spawn(async move { history::load(&root, &known) });
        // Automation may hold the first read back, to see the board load
        // as it does on a slow disk or a large history.
        let hold = (!self.past_read && std::env::var_os("DOVE_AUTOMATION").is_some())
            .then(|| std::env::var("DOVE_AUTOMATION_HOLD_TASKS_MS").ok()?.parse::<u64>().ok())
            .flatten()
            .map(Duration::from_millis);
        self.past_load = Some(cx.spawn(async move |this, cx| {
            if let Some(hold) = hold {
                cx.background_executor().timer(hold).await;
            }
            let loaded = read.await;
            let _ = this.update(cx, |this, cx| {
                this.past_load = None;
                this.past_read = true;
                match loaded {
                    Ok(loaded) => {
                        this.past = loaded.past;
                        this.chat_times = loaded.times;
                    }
                    Err(error) => log::warn!("reading the project's earlier tasks failed: {error:#}"),
                }
                cx.notify();
            });
        }));
    }

    /// The past tasks no open task shows, by index, each with its day.
    fn past_tasks(&self, cx: &App) -> Vec<(usize, Day)> {
        let today = chrono::Local::now().date_naive();
        let store = AgentStore::read_global(cx);
        self.past
            .iter()
            .enumerate()
            .filter(|(_, past)| store.session_of_chat(&past.id, cx).is_none())
            .map(|(ix, past)| (ix, Day::of(day_of_ms(past.updated_at), today)))
            .collect()
    }

    /// The past tasks the board shows: each one dove's closing cut off
    /// (it waits in Needs you, whatever its day), today's done ones not
    /// cleared (every day's with the history open), or those a search finds.
    fn past_shown(&self, past: &[(usize, Day)]) -> Vec<(usize, Day)> {
        let query = self.query.trim().to_lowercase();
        past.iter()
            .copied()
            .filter(|(ix, day)| {
                let task = &self.past[*ix];
                if !query.is_empty() {
                    task.matches(&query)
                } else {
                    task.interrupted.is_some() || (!self.cleared_past.contains(&task.id) && (self.show_earlier || *day == Day::Today))
                }
            })
            .collect()
    }

    /// `past` split into the tasks dove's closing cut off (Needs you) and
    /// the done ones (Done).
    fn split_past(&self, past: &[(usize, Day)]) -> (Vec<(usize, Day)>, Vec<(usize, Day)>) {
        past.iter().copied().partition(|(ix, _)| self.past[*ix].interrupted.is_some())
    }

    /// Open the past task `past` as a task again: the one showing it, else
    /// its chat resumed.
    fn reopen(&mut self, past: &history::Past, window: &mut Window, cx: &mut Context<Self>) -> Option<Entity<AgentSession>> {
        let store = AgentStore::global(cx);
        if let Some(open) = store.read(cx).session_of_chat(&past.id, cx) {
            return Some(open);
        }
        let Some(info) = store.read(cx).startable().cloned() else {
            notify(window, cx, NoticeLevel::Error, "Agents can't start here yet, so the task can't be reopened");
            return None;
        };
        let cwd = if past.cwd.is_dir() { past.cwd.clone() } else { self.deps.project.read(cx).root().to_path_buf() };
        let id = past.id.clone();
        let session = store.update(cx, |store, cx| store.start_resumed(&info, cwd, Some(id), cx));
        // It was done: looking at it again doesn't put it up for review.
        tasks::mark_reviewed(&session, cx);
        Some(session)
    }

    /// Resume a past task dove's closing cut off: its chat reopens and goes
    /// on from where it stopped (as Tasks at once allows), its card moving
    /// to Working.
    fn resume_past(&mut self, past: &history::Past, window: &mut Window, cx: &mut Context<Self>) {
        self.popup = None;
        if let Some(session) = self.reopen(past, window, cx) {
            crate::ai::queue::resume_or_wait(&session, cx);
        }
        cx.notify();
    }

    /// Look through the project for tasks to suggest when it has none: the
    /// newest source files and whether it has a README.
    fn find_ideas(&mut self, cx: &mut Context<Self>) {
        let root = self.deps.project.read(cx).root().to_path_buf();
        let name = self.deps.project.read(cx).name();
        if root.as_os_str().is_empty() {
            return;
        }
        let scan = cx.background_spawn(async move {
            let mut files = Vec::new();
            board::source_files(&root, &root, 0, &mut files);
            files.sort_by_key(|file| std::cmp::Reverse(file.1));
            let newest: Vec<String> = files.into_iter().take(2).map(|(path, _)| path).collect();
            let readme = std::fs::read_dir(&root).is_ok_and(|entries| {
                entries.flatten().any(|entry| entry.file_name().to_string_lossy().to_ascii_lowercase().starts_with("readme"))
            });
            board::ideas(&name, &newest, readme)
        });
        cx.spawn(async move |this, cx| {
            let ideas = scan.await;
            let _ = this.update(cx, |this, cx| {
                this.ideas = ideas.into_iter().map(SharedString::from).collect();
                cx.notify();
            });
        })
        .detach();
    }

    /// Redraw when any task changes; forget tasks that closed.
    fn observe_sessions(&mut self, cx: &mut Context<Self>) {
        let sessions: Vec<Entity<AgentSession>> = AgentStore::read_global(cx).sessions().to_vec();
        let live: HashSet<EntityId> = sessions.iter().map(Entity::entity_id).collect();
        self.observed.retain(|id, _| live.contains(id));
        for session in sessions {
            self.observed
                .entry(session.entity_id())
                .or_insert_with(|| cx.observe(&session, |_, _, cx| cx.notify()));
        }
        self.denied.retain(|id, _| live.contains(id));
        self.allowed.retain(|id, _| live.contains(id));
        if self.open.as_ref().is_some_and(|open| !live.contains(&open.session.entity_id())) {
            self.open = None;
        }
    }

    fn workspace(&self) -> WeakEntity<Workspace> {
        self.deps.workspace.clone()
    }

    // ----- What the board shows -----

    /// Every task of the page's project (a window behind another shows its
    /// own, not the front one's) with what its card needs, needs-you first,
    /// then by latest activity.
    fn cards(&self, cx: &App) -> Vec<card::Card> {
        let today = chrono::Local::now().date_naive();
        let now = SystemTime::now();
        tasks::tasks_of(Some(self.deps.project.read(cx).root()), cx)
            .into_iter()
            .map(|task| {
                let mut card = card(task, today, now, &self.chat_times, cx);
                // A denied request waits on its reason where it was asked;
                // the agent it was for speaks in the reason, as it did in
                // the request.
                if let Some(denied) = self.denied.get(&card.id) {
                    card.task.column = Column::NeedsYou;
                    if card.agents.len() > 1 {
                        card.agents.retain(|(line, _)| line.role.label() != denied.who.as_ref());
                    }
                }
                card
            })
            .collect()
    }

    /// The board's columns: the cards shown in each, by [`Column::ALL`].
    /// The Done column is today's (or, with the history open, every done
    /// task); a search shows every task that matches, cleared ones too.
    fn columns(&self, cards: &[card::Card], cx: &App) -> [Vec<usize>; 4] {
        let searching = !self.query.trim().is_empty();
        let mut columns: [Vec<usize>; 4] = Default::default();
        for (ix, card) in cards.iter().enumerate() {
            let shown = if searching {
                tasks::matches(&card.task, &self.query, cx)
            } else if card.task.column == Column::Done {
                !self.cleared.contains(&card.id) && (self.show_earlier || card.day == Day::Today)
            } else {
                true
            };
            if shown {
                columns[column_ix(card.task.column)].push(ix);
            }
        }
        columns
    }

    /// Done tasks before today, not cleared: "Show 6 earlier tasks".
    fn earlier(&self, cards: &[card::Card], past: &[(usize, Day)]) -> usize {
        let live = cards
            .iter()
            .filter(|card| card.task.column == Column::Done && card.day != Day::Today && !self.cleared.contains(&card.id))
            .count();
        let (_, done) = self.split_past(past);
        live + done.iter().filter(|(ix, day)| *day != Day::Today && !self.cleared_past.contains(&self.past[*ix].id)).count()
    }

    // ----- Opening -----

    fn open_task(&mut self, session: Entity<AgentSession>, window: &mut Window, cx: &mut Context<Self>) {
        self.popup = None;
        self.selected = Some(session.entity_id());
        match &mut self.open {
            Some(open) if open.session == session => {}
            Some(open) => {
                open.session = session.clone();
                open.view.update(cx, |view, cx| view.set_session(session, window, cx));
            }
            None => {
                let view = cx.new(|cx| TaskView::new(session.clone(), Host::AgentsTab, window, cx));
                self.open = Some(OpenTask { session, view });
            }
        }
        cx.notify();
    }

    fn close_task(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open = None;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn open_in_code(&mut self, session: Entity<AgentSession>, window: &mut Window, cx: &mut Context<Self>) {
        self.popup = None;
        crate::panes::agents_panel::open_task(session, window, cx);
    }

    fn open_first_match(&mut self, cx: &mut Context<Self>) {
        let cards = self.cards(cx);
        let columns = self.columns(&cards, cx);
        if let Some(ix) = columns.iter().flatten().next() {
            self.selected = Some(cards[*ix].id);
            self.keyboard = true;
            cx.notify();
        }
    }

    // ----- Decisions on the card -----

    /// Allow the request `request` of `session`'s task: once.
    fn allow(&mut self, session: &Entity<AgentSession>, request: &Arc<str>, cx: &mut Context<Self>) {
        if !tasks::answer(session, request, Answer::Allow, cx) {
            return;
        }
        self.popup = None;
        self.allowed.insert(session.entity_id(), Instant::now());
        // The green outline fades once its time is up.
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(ALLOWED_FOR).await;
            let _ = this.update(cx, |this, cx| {
                this.allowed.retain(|_, at| at.elapsed() < ALLOWED_FOR);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Deny the request, then offer to tell the agent why.
    fn deny(&mut self, session: &Entity<AgentSession>, request: &Arc<str>, who: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        if !tasks::answer(session, request, Answer::Deny, cx) {
            return;
        }
        self.popup = None;
        let input = cx.new(|cx| TextareaState::new(window, cx).auto_grow(2, 6).submit_on_enter(true));
        input.update(cx, |input, cx| input.focus(window, cx));
        let id = session.entity_id();
        let session = session.clone();
        let events = cx.subscribe_in(&input, window, move |this, _, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { secondary: false, shift: false } = event {
                this.send_reason(&session, window, cx);
            }
        });
        self.denied.insert(id, Denied { who, input, _events: events });
        cx.notify();
    }

    /// Send the reason written after Deny to the task's agent.
    fn send_reason(&mut self, session: &Entity<AgentSession>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(denied) = self.denied.remove(&session.entity_id()) else { return };
        let text = denied.input.read(cx).value().trim().to_string();
        if !text.is_empty() {
            session.update(cx, |session, cx| {
                // A lead whose turn ended while its agents run takes it as
                // a new prompt; one mid-turn, as a steer.
                if session.is_busy() { session.steer(text, Vec::new(), cx) } else { session.prompt(text, Vec::new(), cx) }
            });
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn skip_reason(&mut self, session: &Entity<AgentSession>, window: &mut Window, cx: &mut Context<Self>) {
        self.denied.remove(&session.entity_id());
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// Answer an agent's question with one of its choices.
    fn choose(&mut self, session: &Entity<AgentSession>, request: &Arc<str>, option: Arc<str>, cx: &mut Context<Self>) {
        self.popup = None;
        let request = request.clone();
        session.update(cx, |session, cx| session.respond(request, option, cx));
        cx.notify();
    }

    fn compact(&mut self, session: &Entity<AgentSession>, cx: &mut Context<Self>) {
        self.popup = None;
        session.update(cx, |session, cx| session.compact(cx));
        cx.notify();
    }

    /// Review: the Changes view, reviewing the task.
    fn review(&mut self, session: Entity<AgentSession>, window: &mut Window, cx: &mut Context<Self>) {
        self.popup = None;
        crate::pages::changes::review_task(session, None, window, cx);
    }

    /// Merge the task's branch into the branch it started from.
    fn merge_branch(&mut self, session: &Entity<AgentSession>, window: &mut Window, cx: &mut Context<Self>) {
        self.popup = None;
        tasks::branch::merge(session, window, cx);
        cx.notify();
    }

    /// Throw the task's branch and its worktree away, asking first.
    fn discard_branch(&mut self, session: &Entity<AgentSession>, window: &mut Window, cx: &mut Context<Self>) {
        self.popup = None;
        tasks::branch::discard(session, window, cx);
        cx.notify();
    }

    /// Pause every working agent of the task; they go on when resumed.
    fn pause(&mut self, session: &Entity<AgentSession>, cx: &mut Context<Self>) {
        self.popup = None;
        tasks::pause(session, None, cx);
        cx.notify();
    }

    /// Wake the task's paused agents.
    fn resume(&mut self, session: &Entity<AgentSession>, cx: &mut Context<Self>) {
        self.popup = None;
        tasks::resume(session, None, cx);
        cx.notify();
    }

    /// Stop the task and keep what it changed: it is done, its changes kept.
    fn stop_keep(&mut self, session: &Entity<AgentSession>, cx: &mut Context<Self>) {
        self.popup = None;
        session.update(cx, |session, cx| session.cancel(cx));
        tasks::mark_reviewed(session, cx);
        cx.notify();
    }

    /// Stop the task (when it still works) and put back every file it
    /// changed, asking first when a file changed since.
    fn undo_task(&mut self, session: Entity<AgentSession>, window: &mut Window, cx: &mut Context<Self>) {
        self.popup = None;
        session.update(cx, |session, cx| {
            if session.is_working() {
                session.cancel(cx)
            }
        });
        // One still waiting for a free slot never starts.
        crate::ai::queue::forget(session.entity_id(), cx);
        let plan = {
            let s = session.read(cx);
            let edits = crate::changes::edits::session_edits(s.items(), s.worker_edits());
            let files = crate::changes::edits::folded_edits(&edits, s.cwd());
            crate::changes::edits::undo_plan(&files, |path| std::fs::read_to_string(path).ok())
        };
        let mut warnings = Vec::new();
        if !plan.edited_since.is_empty() {
            warnings.push(format!("{} changed since; undoing drops those changes too.", names(&plan.edited_since)));
        }
        if !plan.unrestorable.is_empty() {
            warnings.push(format!("{} can't be restored (its earlier text is unknown).", names(&plan.unrestorable)));
        }
        let finish = move |window: &mut Window, cx: &mut App| {
            let errors = crate::changes::edits::apply_undo(&plan);
            if errors.is_empty() {
                let count = plan.steps.len();
                notify(window, cx, NoticeLevel::Success, if count == 1 { "Restored 1 file".to_string() } else { format!("Restored {count} files") });
            } else {
                notify(window, cx, NoticeLevel::Error, format!("Couldn't restore {}", errors.join("; ")));
            }
            crate::workspace::close_removed(plan.removed(), window, cx);
            tasks::mark_undone(&session, cx);
            tasks::mark_reviewed(&session, cx);
        };
        if warnings.is_empty() {
            finish(window, cx);
            cx.notify();
            return;
        }
        let answer = Confirm::new("Undo this task's changes?").detail(warnings.join("\n")).danger("Undo").cancel("Cancel").ask(window, cx);
        window
            .spawn(cx, async move |cx| {
                if let Some(0) = answer.await {
                    let _ = cx.update(|window, cx| finish(window, cx));
                }
            })
            .detach();
    }

    /// "Branch into a new task" and "Start a follow-up task": the composer,
    /// carrying the original's brief and a summary of it into the task it
    /// starts next; you say what the new task is.
    fn follow_up(&mut self, session: &Entity<AgentSession>, branch: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.popup = None;
        let s = session.read(cx);
        let title = tasks::title(s);
        let items = s.items();
        let brief = items.iter().find_map(|item| match item {
            Item::User { text, .. } => Some(text.as_str()),
            _ => None,
        });
        let plan = items
            .iter()
            .rev()
            .find_map(|item| match item {
                Item::Plan { entries, .. } => Some(entries),
                _ => None,
            })
            .map(|entries| entries.iter().map(|entry| (entry.text.as_str(), entry.status == dove_agents::PlanStatus::Done)).collect())
            .unwrap_or_default();
        let files = s
            .work()
            .files()
            .iter()
            .map(|file| {
                let path = file.path.strip_prefix(s.cwd()).unwrap_or(&file.path);
                (path.to_string_lossy().replace('\\', "/"), Some((file.added, file.removed)))
            })
            .collect();
        let report = items.iter().rev().find_map(|item| match item {
            Item::Assistant { text, .. } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        });
        let context = board::carried_context(&board::Carried {
            branch,
            title: &title,
            brief,
            plan,
            files,
            notes: s.compactions().last().map(|compaction| compaction.summary.as_str()),
            report,
        });
        self.carry_into_composer(title, context, branch, window, cx);
    }

    /// "Start a follow-up task" on a task that ran before: what it carries
    /// comes from its saved chat; it isn't reopened.
    fn follow_up_past(&mut self, past: &history::Past, window: &mut Window, cx: &mut Context<Self>) {
        self.popup = None;
        let context = board::carried_context(&board::Carried {
            branch: false,
            title: &past.title,
            brief: past.brief.as_deref(),
            plan: past.plan.iter().map(|(step, done)| (step.as_str(), *done)).collect(),
            files: past.files.iter().map(|path| (path.clone(), None)).collect(),
            notes: past.notes.as_deref(),
            report: past.report.as_deref(),
        });
        self.carry_into_composer(past.title.clone(), context, false, window, cx);
    }

    /// The composer, carrying `context` from the task `title` into the
    /// next task it starts.
    fn carry_into_composer(&mut self, title: SharedString, context: String, branch: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.carry = Some((title, branch));
        self.close_task(window, cx);
        self.new_task.update(cx, |composer, cx| {
            composer.carry(Some(context), cx);
            composer.focus(window, cx);
        });
    }

    /// Drop what the composer carries: the next task starts on its own.
    fn drop_carry(&mut self, cx: &mut Context<Self>) {
        self.carry = None;
        self.new_task.update(cx, |composer, cx| composer.carry(None, cx));
        cx.notify();
    }

    /// Copy summary: the task's title, outcome, files and its last answer.
    fn copy_summary(&mut self, card: &card::Card, cx: &mut Context<Self>) {
        self.popup = None;
        let session = card.task.session.read(cx);
        let mut text = format!("{}\n{}\n", card.task.title, card.task.outcome.label());
        for file in session.work().files() {
            text.push_str(&format!("- {} (+{} −{})\n", file.path.display(), file.added, file.removed));
        }
        if let Some(answer) = session.items().iter().rev().find_map(|item| match item {
            Item::Assistant { text, .. } => Some(text),
            _ => None,
        }) {
            text.push('\n');
            text.push_str(answer);
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        cx.notify();
    }

    fn remove_from_board(&mut self, id: EntityId, cx: &mut Context<Self>) {
        self.popup = None;
        self.cleared.insert(id);
        cx.notify();
    }

    /// Clear: today's done tasks leave the board (they stay in search).
    fn clear_done(&mut self, cx: &mut Context<Self>) {
        self.popup = None;
        let cards = self.cards(cx);
        self.cleared
            .extend(cards.iter().filter(|card| card.task.column == Column::Done && card.day == Day::Today).map(|card| card.id));
        let (_, past) = self.split_past(&self.past_tasks(cx));
        self.cleared_past.extend(past.into_iter().filter(|(_, day)| *day == Day::Today).map(|(ix, _)| self.past[ix].id.clone()));
        cx.notify();
    }

    /// Change model: the task's model, from the model picker at `at`.
    fn pick_model(&mut self, session: Entity<AgentSession>, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        self.popup = None;
        cx.notify();
        let current = session.read(cx).models().0.clone();
        let this = cx.weak_entity();
        crate::ai::picker::Request::new(format!("agents-model-{}", session.entity_id()), current)
            .tools()
            .at(Bounds::new(at, size(px(1.), px(1.))))
            .open(window, cx, move |model, _, _, cx| {
                let _ = this.update(cx, |this, cx| this.set_model(&session, model, cx));
            });
    }

    fn set_model(&mut self, session: &Entity<AgentSession>, model: Arc<str>, cx: &mut Context<Self>) {
        self.popup = None;
        session.update(cx, |session, cx| session.set_model(model, cx));
        // A task the budget holds goes on with the model picked for it
        // ("Pick a cheaper model").
        if tasks::budget::holds(session, cx) {
            tasks::budget::go_on(session, cx);
        }
        cx.notify();
    }

    fn start_rename(&mut self, session: &Entity<AgentSession>, window: &mut Window, cx: &mut Context<Self>) {
        self.popup = None;
        let title = tasks::title(session.read(cx));
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            input.set_value(title, window, cx);
            input
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        let target = session.clone();
        let events = cx.subscribe_in(&input, window, move |this, input, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { .. } => {
                let title = input.read(cx).value().trim().to_string();
                if !title.is_empty() {
                    target.update(cx, |session, cx| session.rename(title.clone().into(), cx));
                    // Saved with its chat, as the chat history saves a rename.
                    if let Some(id) = target.read(cx).session_id().cloned() {
                        cx.background_spawn(async move {
                            if let Err(error) = dove_agents::native::sessions().and_then(|store| store.set_title(&id, &title, false)) {
                                log::error!("renaming the task failed: {error:#}");
                            }
                        })
                        .detach();
                    }
                }
                this.renaming = None;
                this.focus_handle.focus(window, cx);
                cx.notify();
            }
            InputEvent::Blur => {
                this.renaming = None;
                cx.notify();
            }
            _ => {}
        });
        self.renaming = Some((session.entity_id(), input, events));
        cx.notify();
    }

    /// Pause one agent of a task (the agent popover's Pause).
    fn pause_agent(&mut self, session: &Entity<AgentSession>, agent: Arc<str>, cx: &mut Context<Self>) {
        self.popup = None;
        tasks::pause(session, Some(&agent), cx);
        cx.notify();
    }

    /// Open chat: the agent's own transcript.
    fn open_agent_chat(&mut self, session: Entity<AgentSession>, agent: Arc<str>, window: &mut Window, cx: &mut Context<Self>) {
        self.popup = None;
        let _ = self.workspace().update(cx, |workspace, cx| workspace.open_agent_chat(session, Some(agent), window, cx));
    }

    /// See files: the files a request names, with their sizes.
    fn see_files(&mut self, card: &card::Card, anchor: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(pending) = &card.pending else { return };
        let files = pending
            .files
            .iter()
            .map(|path| FileRow { path: path.clone(), bytes: std::fs::metadata(path).ok().map(|meta| meta.len()) })
            .collect();
        self.popup = Some(Popup::Files { session: card.task.session.clone(), request: pending.id.clone(), files, anchor });
        cx.notify();
    }

    // ----- Keys -----

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let typing = self.search.read(cx).focus_handle(cx).is_focused(window)
            || self.renaming.is_some()
            || self.denied.values().any(|denied| denied.input.read(cx).focus_handle(cx).is_focused(window));
        if key == "escape" {
            if self.popup.take().is_some() {
            } else if typing && !self.query.is_empty() {
                self.clear_search(window, cx);
            } else if self.open.is_some() {
                self.close_task(window, cx);
            } else {
                self.selected = None;
                self.keyboard = false;
                self.hints = None;
                self.composing = false;
            }
            self.focus_handle.focus(window, cx);
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if typing || !self.focus_handle.contains_focused(window, cx) && !self.focus_handle.is_focused(window) {
            return;
        }
        let dir = match key {
            "up" => Some(Dir::Up),
            "down" => Some(Dir::Down),
            "left" => Some(Dir::Left),
            "right" => Some(Dir::Right),
            _ => None,
        };
        if let Some(dir) = dir {
            if !self.focus_handle.is_focused(window) {
                return;
            }
            let cards = self.cards(cx);
            let columns = self.columns(&cards, cx);
            if crate::narrow::Fit::of(window).board_tabs {
                // A narrow window: one column, two cards to a row.
                let cut_off = !self.split_past(&self.past_shown(&self.past_tasks(cx))).0.is_empty();
                let shown = &columns[column_ix(self.narrow_column(&columns, cut_off))];
                let at = self.selected.and_then(|id| shown.iter().position(|ix| cards[*ix].id == id));
                if let Some(next) = board::grid_step(shown.len(), 2, at, dir) {
                    self.selected = Some(cards[shown[next]].id);
                    self.keyboard = true;
                }
            } else {
                let lens: Vec<usize> = columns.iter().map(Vec::len).collect();
                let at = self.selected.and_then(|id| {
                    columns.iter().enumerate().find_map(|(column, ixs)| ixs.iter().position(|ix| cards[*ix].id == id).map(|row| (column, row)))
                });
                if let Some((column, row)) = board::step(&lens, at, dir) {
                    self.selected = Some(cards[columns[column][row]].id);
                    self.keyboard = true;
                }
            }
            self.hints.get_or_insert_with(Instant::now);
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if !self.focus_handle.is_focused(window) {
            return;
        }
        match key {
            "/" => {
                self.search.update(cx, |search, cx| search.focus(window, cx));
                cx.stop_propagation();
            }
            "f2" => {
                if let Some(session) = self.selected_session(cx) {
                    self.start_rename(&session, window, cx);
                    cx.stop_propagation();
                }
            }
            // Letters answer what the focused card asks: A allows, D denies.
            // Not while it waits on a Deny's reason: that box hides the
            // next request.
            "a" | "d" if !event.keystroke.modifiers.modified() => {
                let card = self.selected.and_then(|id| self.cards(cx).into_iter().find(|card| card.id == id)).filter(|card| !self.denied.contains_key(&card.id));
                if let Some((card, pending)) = card.and_then(|card| card.pending.clone().map(|pending| (card, pending))) {
                    let session = card.task.session.clone();
                    if key == "a" && pending.allow.is_some() {
                        self.allow(&session, &pending.id, cx);
                    } else if key == "d" && pending.deny.is_some() {
                        self.deny(&session, &pending.id, pending.who.clone(), window, cx);
                    }
                    cx.stop_propagation();
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    /// The column a narrow window shows: the one picked, else what needs
    /// you when anything does (a card, or a task dove's closing cut off:
    /// `cut_off`), else what is at work.
    fn narrow_column(&self, columns: &[Vec<usize>; 4], cut_off: bool) -> Column {
        self.narrow_column
            .unwrap_or(if columns[column_ix(Column::NeedsYou)].is_empty() && !cut_off { Column::Working } else { Column::NeedsYou })
    }

    /// Enter on the selected card (`actions::OpenSelectedTask`, rebindable
    /// in Settings › Keyboard shortcuts): open its task.
    fn open_selected(&mut self, _: &crate::actions::OpenSelectedTask, window: &mut Window, cx: &mut Context<Self>) {
        let card = self.selected.filter(|_| self.focus_handle.is_focused(window)).and_then(|id| self.cards(cx).into_iter().find(|card| card.id == id));
        let Some(card) = card else {
            cx.propagate();
            return;
        };
        self.open_task(card.task.session, window, cx);
    }

    /// Ctrl Enter on the selected card (`actions::AllowSelectedRequest`):
    /// allow what it asks.
    fn allow_selected(&mut self, _: &crate::actions::AllowSelectedRequest, window: &mut Window, cx: &mut Context<Self>) {
        let card = self.selected.filter(|_| self.focus_handle.is_focused(window)).and_then(|id| self.cards(cx).into_iter().find(|card| card.id == id));
        let Some(card) = card else {
            cx.propagate();
            return;
        };
        if let Some(pending) = card.pending.as_ref().filter(|pending| pending.allow.is_some() && !self.denied.contains_key(&card.id)) {
            self.allow(&card.task.session, &pending.id, cx);
        }
    }

    fn selected_session(&self, cx: &App) -> Option<Entity<AgentSession>> {
        let id = self.selected?;
        AgentStore::read_global(cx).sessions().iter().find(|session| session.entity_id() == id).cloned()
    }

    fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |search, cx| search.set_value("", window, cx));
        self.query = SharedString::default();
        cx.notify();
    }

    /// "Start a task about the minimap": the composer, with the search.
    fn start_from_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.query.trim().to_string();
        self.clear_search(window, cx);
        self.new_task.update(cx, |composer, cx| composer.set_text(&text, window, cx));
        self.composing = true;
    }

    fn start_idea(&mut self, idea: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.new_task.update(cx, |composer, cx| composer.set_text(idea, window, cx));
    }

    /// "New task": the composer, focused.
    pub(super) fn compose(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.composing = true;
        self.new_task.update(cx, |composer, cx| composer.focus(window, cx));
        cx.notify();
    }
}

/// A request a card shows: how it reads and how to answer it.
#[derive(Clone)]
pub(crate) struct Pending {
    pub id: Arc<str>,
    pub ask: Ask,
    /// The agent that asked (its id among the task's agents); `None` for
    /// the task's own request.
    pub agent: Option<Arc<str>>,
    /// The agent that asked, by its role's word ("Reviewer").
    pub who: SharedString,
    pub allow: Option<Arc<str>>,
    pub deny: Option<Arc<str>>,
    /// A question's answers to pick from.
    pub choices: Vec<(Arc<str>, SharedString)>,
    /// The files the request touches (See files).
    pub files: Vec<PathBuf>,
    /// What the agent said about it (See files' note).
    pub note: Option<SharedString>,
}

/// `task` with what its card shows beyond the summary.
fn card(task: TaskSummary, today: chrono::NaiveDate, now: SystemTime, times: &HashMap<Arc<str>, history::Times>, cx: &App) -> card::Card {
    let id = task.session.entity_id();
    let session = task.session.read(cx);
    let items = session.items();
    // A wait that retries by itself is no request to answer (sheet 151912).
    let pending = session.approvals().find(|approval| !crate::flow_runs::trouble::waits_by_itself(&approval.id)).map(|approval| pending(approval, &task, session));
    let tests = board::tests_result(items.iter().filter_map(|item| match item {
        Item::Tool(call) if call.kind == ToolKind::Execute => Some(call.output.as_str()),
        _ => None,
    }));
    // What the failed agent's run printed: its own transcript's, or the
    // lead's for the lead.
    let failed = task.failure.as_ref().and_then(|failure| {
        let items = match &failure.agent {
            Some(agent) => session.worker_session(agent).map(|worker| worker.read(cx).items())?,
            None => items,
        };
        board::failed_output(items.iter().filter_map(|item| match item {
            Item::Tool(call) if call.status == ToolStatus::Failed => Some(call.output.as_str()),
            _ => None,
        }))
    });
    let compacting = session.compacting().map(|compacting| card::Compacting {
        turns: compacting.turns,
        messages: compacting.messages,
        done: (compacting.written > 0).then(|| board::notes_done(compacting.written, compacting.expected)),
        left: board::notes_left(
            compacting.written,
            compacting.expected,
            compacting.writing_since.map(|(at, written)| (at.elapsed(), written)),
        ),
    });
    let phase = phase(&task, items);
    // The budget holds it; else the provider notice its lead retries on,
    // unless it did something since: its agents wait on the same provider.
    let budget = (session.is_working() && tasks::budget::holds(&task.session, cx)).then(|| (board::Stall::Budget, String::new()));
    let stall = session.is_working().then(|| {
        items.iter().rev().find_map(|item| match item {
            Item::Notice { text, .. } => Some(board::Stall::of(text).map(|stall| (stall, text.clone()))),
            Item::Assistant { .. } | Item::Tool(_) => Some(None),
            _ => None,
        })
    });
    let stall = budget.or(stall.flatten().flatten());
    // Its chat's creation and last change when it has one (a task dove
    // reopened keeps its age and day), else its events in this run.
    let at = |ms: i64| SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(u64::try_from(ms).unwrap_or(0));
    let chat = session.session_id().and_then(|id| times.get(id));
    let since = |elapsed: std::time::Duration| now.checked_sub(elapsed).unwrap_or(now);
    let started = chat.map_or_else(|| since(task.started.elapsed()), |times| at(times.created));
    let finished = chat.map_or_else(|| since(task.last_activity.elapsed()), |times| at(times.updated));
    let day = Day::of(chrono::DateTime::<chrono::Local>::from(finished).date_naive(), today);
    let set = crate::changes::sessions::existing(&task.session, cx);
    // The agent that asked, or that failed, speaks in its section below
    // (89667's failed card lists only the Tester that waits). A request
    // with its own card (149755) names no one: the asker keeps its line.
    let carded = pending.as_ref().is_some_and(|pending| session.approvals().any(|approval| approval.id == pending.id && crate::approvals::has_card(approval)));
    let speaker = pending
        .as_ref()
        .filter(|_| !carded)
        .and_then(|pending| pending.agent.as_deref())
        .or_else(|| task.failure.as_ref().and_then(|failure| failure.agent.as_deref()));
    let agents = agent_lines(&task, session, speaker, set.as_ref().map(|set| set.read(cx)));
    card::Card { id, task, pending, tests, failed, compacting, phase, agents, day, started, finished, stall }
}

/// `task`'s agents as its card lists them, each with whether it is lit:
/// the one that asked what the card shows (`requester`) speaks in the
/// request, unless it is the only one (then it says what it was given); a
/// finished agent whose lines are still to keep says how many ("4 lines
/// to keep") and is who the others wait for; one at work says what it
/// does ("editing vt/parser.rs").
fn agent_lines(task: &TaskSummary, session: &AgentSession, requester: Option<&str>, set: Option<&crate::changes::ChangeSet>) -> Vec<(AgentLine, bool)> {
    use dove_agents::Status;
    let subagents = session.subagents();
    let to_keep = |line: &AgentLine| -> usize {
        let Some(agent) = subagents.iter().find(|agent| agent.id == line.name) else { return 0 };
        if !matches!(agent.status, Status::Done | Status::Exited | Status::Idle) {
            return 0;
        }
        match set {
            Some(set) => tasks::lines_to_keep(set, &agent.id),
            // No change set yet: nothing of its was kept or undone.
            None => session
                .worker_edits()
                .iter()
                .filter(|edit| !edit.held && (edit.agent == agent.id || *edit.agent == *agent.name))
                .filter_map(|edit| edit.call.diff.as_ref())
                .map(|diff| {
                    let (added, removed) = crate::changes::edits::line_counts(diff.old_text.as_deref(), &diff.new_text);
                    added + removed
                })
                .sum(),
        }
    };
    let keeps: Vec<usize> = task.agents.iter().map(to_keep).collect();
    let waits_on = task.agents.iter().zip(&keeps).find(|(_, keep)| **keep > 0).map(|(line, _)| line.role);
    let alone = task.agents.len() == 1;
    let mut lines = Vec::new();
    for (line, keep) in task.agents.iter().zip(keeps) {
        let mut line = line.clone();
        let mut lit = line.working;
        if requester == Some(&*line.name) {
            if !alone {
                continue;
            }
            if let Some(agent) = subagents.iter().find(|agent| agent.id == line.name) {
                line.activity = agent.task.lines().next().unwrap_or_default().trim().to_string().into();
            }
        } else if keep > 0 {
            line.activity = if keep == 1 { "1 line to keep".into() } else { format!("{keep} lines to keep").into() };
            lit = true;
        } else if line.activity.starts_with("waits for ")
            && let Some(role) = waits_on.filter(|role| *role != line.role)
        {
            line.activity = format!("waits for {}", role.label()).into();
        }
        lines.push((line, lit));
    }
    lines
}

/// How `approval` shows on `task`'s card.
fn pending(approval: &Approval, task: &TaskSummary, session: &AgentSession) -> Pending {
    let parts = tasks::request_parts(&approval.title, approval.detail.as_deref());
    let agent = parts.agent.as_deref().and_then(|name| {
        session.subagents().iter().find(|agent| agent.name == name || &*agent.id == name).map(|agent| agent.id.clone())
    });
    let who: SharedString = match &parts.agent {
        Some(name) => tasks::role_of(session, name).label().into(),
        // The lead's own: a lone agent's word, else AI's.
        None if task.agents.len() == 1 => task.agents[0].role.label().into(),
        None => Role::Ai.label().into(),
    };
    let question = Approval::is_ask(&approval.id);
    let mut ask = board::ask(&who, &parts);
    // A request to change files says what it does to which:
    // "Worker wants to delete 3 files in crates/dove/src/settings_v1/".
    if ask.command.is_none()
        && !question
        && let Some((verb, subject)) = approval.detail.as_deref().and_then(tasks::file_request)
    {
        ask.line = format!("{who} wants to {verb} {subject}");
    }
    let call = approval.tool.as_ref().and_then(|tool| {
        session.items().iter().find_map(|item| match item {
            Item::Tool(call) if &call.id == tool => Some(call),
            _ => None,
        })
    });
    let mut files: Vec<PathBuf> = call
        .filter(|call| matches!(call.kind, ToolKind::Edit | ToolKind::Delete | ToolKind::Move))
        .map(|call| call.locations.clone())
        .unwrap_or_default();
    if files.is_empty() && ask.command.is_none() {
        files = board::request_files(approval.detail.as_deref()).into_iter().map(|path| session.cwd().join(path)).collect();
    }
    let note = approval
        .detail
        .as_deref()
        .filter(|detail| ask.command.is_none() && !detail.trim_start().starts_with('{'))
        .map(|detail| SharedString::from(detail.trim().to_string()));
    // A pause offers its card's answers (Stop · Change approach ·
    // Continue), never an Allow ([`tasks::offers`]).
    let waits = tasks::Waits::of(approval);
    if let Some(paused) = tasks::offers::paused(waits, &approval.title, approval.detail.as_deref()) {
        ask = board::Ask { line: paused, command: None };
    }
    let choices = if question {
        approval
            .options
            .iter()
            .filter(|option| matches!(option.kind, dove_agents::ApprovalKind::Choice | dove_agents::ApprovalKind::Pick))
            .map(|option| (option.id.clone(), option.label.clone().into()))
            .collect()
    } else if waits == tasks::Waits::Permission {
        Vec::new()
    } else {
        tasks::offers::offers(approval)
            .into_iter()
            .filter_map(|offer| match offer.does {
                tasks::Does::Send(option) => Some((option, offer.label)),
                tasks::Does::Open => None,
            })
            .collect()
    };
    Pending {
        id: approval.id.clone(),
        who,
        allow: tasks::option_for(approval, Answer::Allow),
        deny: tasks::option_for(approval, Answer::Deny),
        choices,
        files,
        note,
        ask,
        agent,
    }
}

/// What a working task with no agents and no plan is doing: waiting for a
/// free slot (Settings › Agents › Tasks at once holds it), planning (it
/// reads and thinks before it splits the work), working alone (its lead
/// changes files or runs commands itself) or answering (it writes an
/// answer).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    Queued,
    Planning,
    Alone,
    Answering,
    Underway,
}

fn phase(task: &TaskSummary, items: &[Item]) -> Phase {
    let split = !task.agents.is_empty() || !task.steps.is_empty();
    phase_of(task.queued, split, task.alone, task.column, items)
}

/// [`phase`] from what decides it: held for a slot (`queued`), its work
/// handed to agents or planned in steps (`split`), its lead working alone.
fn phase_of(queued: bool, split: bool, alone: bool, column: Column, items: &[Item]) -> Phase {
    if queued {
        return Phase::Queued;
    }
    if split {
        return Phase::Underway;
    }
    if alone {
        return Phase::Alone;
    }
    // Since the last prompt: an answer being written, or not yet.
    let since = items.iter().rposition(|item| matches!(item, Item::User { .. })).map_or(items, |ix| &items[ix + 1..]);
    if since.iter().any(|item| matches!(item, Item::Assistant { text, .. } if !text.trim().is_empty())) || column != Column::Working {
        Phase::Answering
    } else {
        Phase::Planning
    }
}

fn column_ix(column: Column) -> usize {
    Column::ALL.iter().position(|c| *c == column).unwrap_or(0)
}

/// "settings.rs and gutter.rs".
fn names(paths: &[PathBuf]) -> String {
    let names: Vec<String> = paths
        .iter()
        .map(|path| path.file_name().map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned()))
        .collect();
    match names.as_slice() {
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
        [] => String::new(),
    }
}

impl EventEmitter<PanelEvent> for AgentsPage {}

impl Focusable for AgentsPage {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for AgentsPage {
    fn panel_name(&self) -> &'static str {
        PANEL_NAME
    }

    fn dump(&self, _: &App) -> PanelState {
        PanelState::new(PANEL_NAME)
    }
}

impl Panel for AgentsPage {
    fn tab_name(&self, _: &App) -> Option<SharedString> {
        Some("Agents".into())
    }

    fn title(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        "Agents"
    }

    fn zoom_control(&self, _: &App) -> Option<PanelControl> {
        None
    }
}

impl Render for AgentsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.drawn {
            self.drawn = true;
            self.read_past(cx);
        }
        if crate::pages::flows::shown(self.deps.project.read(cx).root(), cx) {
            let deps = self.deps.clone();
            let flows = self.flows.get_or_insert_with(|| cx.new(|cx| crate::pages::flows::FlowsPage::new(deps, window, cx))).clone();
            return div().size_full().child(flows).into_any_element();
        }
        // Open task, from the notice in another view.
        if let Some(session) = cx.try_global::<notice::OpenRequest>().and_then(|request| request.0.clone()) {
            cx.global_mut::<notice::OpenRequest>().0 = None;
            self.open_task(session, window, cx);
        }
        // Reopen a past task, from Ctrl K `#`, once the past tasks are read.
        if self.past_read
            && let Some(chat) = cx.try_global::<notice::OpenPastRequest>().and_then(|request| request.0.clone())
        {
            cx.global_mut::<notice::OpenPastRequest>().0 = None;
            if let Some(past) = self.past.iter().find(|past| past.id == chat).cloned() {
                cx.defer_in(window, move |this, window, cx| {
                    if let Some(session) = this.reopen(&past, window, cx) {
                        this.open_task(session, window, cx);
                    }
                });
            }
        }
        let t = tokens(cx);
        // Loading until the agents and the project's earlier tasks are read.
        let loading = AgentStore::read_global(cx).loading() || !self.past_read;
        let cards = self.cards(cx);
        let columns = self.columns(&cards, cx);
        let past = self.past_tasks(cx);
        let past_shown = self.past_shown(&past);
        let earlier = self.earlier(&cards, &past);
        if self.hints.is_some_and(|at| at.elapsed() >= HINTS_FOR) {
            self.hints = None;
        }
        let total = cards.len() + past.len();
        let found = columns.iter().map(Vec::len).sum::<usize>() + past_shown.len();
        let empty = !loading && total == 0;
        let no_match = !loading && !empty && !self.query.trim().is_empty() && found == 0;
        let dock = Dock::of(self.composing, self.open.is_some(), self.carry.is_some(), empty, crate::narrow::Fit::of(window).board_tabs);
        let board = div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(t.panel_bg)
            .child(self.render_header(total, found, loading, dock.button, window, cx))
            .children(self.render_banner(&cards, cx))
            .map(|this| {
                if loading {
                    this.child(states::loading_columns(&t, cx))
                } else if empty {
                    this.child(states::empty_project(
                        self.deps.project.read(cx).name(),
                        &self.ideas,
                        cx.listener(|this, idea: &SharedString, window, cx| this.start_idea(idea, window, cx)),
                        &t,
                    ))
                } else if crate::narrow::Fit::of(window).board_tabs {
                    this.child(self.render_narrow_board(&cards, &columns, &past_shown, earlier, window, cx))
                } else {
                    this.child(self.render_columns(&cards, &columns, &past_shown, earlier, window, cx))
                }
            })
            .when(dock.composer, |this| {
                this.child(self.render_dock(cx))
            })
            .when(no_match, |this| {
                this.child(states::no_match(
                    &self.query,
                    total,
                    cx.listener(|this, _: &ClickEvent, window, cx| this.clear_search(window, cx)),
                    cx.listener(|this, _: &ClickEvent, window, cx| this.start_from_search(window, cx)),
                    &t,
                ))
            })
            .when(self.hints.is_some(), |this| this.child(states::key_hints(&t)));
        div()
            .id("agents-page")
            .key_context("AgentsPage")
            .track_focus(&self.focus_handle)
            // An open popover takes Esc before the open task's box would
            // take it as Stop.
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() && this.popup.take().is_some() {
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .on_key_down(cx.listener(Self::key_down))
            .on_action(cx.listener(Self::open_selected))
            .on_action(cx.listener(Self::allow_selected))
            .flex()
            .size_full()
            .bg(t.hairline)
            .gap(px(1.))
            .child(board)
            .when_some(self.open.as_ref(), |this, open| this.child(self.render_task_column(open, cx)))
            .children(self.render_popup(&cards, cx))
            .into_any_element()
    }
}

/// The past tasks of the project at `root`, newest first, as Ctrl K `#`
/// lists them. Blocking (SQLite): call it off the UI thread.
pub fn read_past(root: &std::path::Path) -> Vec<Past> {
    history::load(root, &[]).map(|loaded| loaded.past).unwrap_or_else(|error| {
        log::warn!("reading the project's earlier tasks failed: {error:#}");
        Vec::new()
    })
}

/// The local day of `ms` (Unix milliseconds).
fn day_of_ms(ms: i64) -> chrono::NaiveDate {
    use chrono::TimeZone as _;
    chrono::Local.timestamp_millis_opt(ms).single().map_or_else(|| chrono::Local::now().date_naive(), |at| at.date_naive())
}

/// Whether the board shows its composer, and its "New task" button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Dock {
    composer: bool,
    button: bool,
}

impl Dock {
    /// A wide window keeps the composer under the board; a narrow one opens
    /// it from "New task", unless the project is empty or a task is carried
    /// in. An open task's side chat hides it at any width (its box only
    /// queues into that task), so "New task" shows there too and opens it.
    fn of(composing: bool, open: bool, carry: bool, empty: bool, narrow: bool) -> Self {
        let by_itself = !open && (carry || empty || !narrow);
        Self { composer: composing || by_itself, button: !by_itself }
    }
}

#[cfg(test)]
mod tests {
    use core::prelude::v1::test;

    use dove_agents::ToolCall;

    use super::*;

    #[test]
    fn new_task_shows_whenever_a_side_chat_hides_the_composer() {
        // A wide board keeps its composer; a side chat hides it behind "New task".
        assert_eq!(Dock::of(false, false, false, false, false), Dock { composer: true, button: false });
        assert_eq!(Dock::of(false, true, false, false, false), Dock { composer: false, button: true });
        assert_eq!(Dock::of(true, true, false, false, false), Dock { composer: true, button: true });
        // A narrow board opens it from "New task", side chat or not.
        assert_eq!(Dock::of(false, false, false, false, true), Dock { composer: false, button: true });
        assert_eq!(Dock::of(false, true, false, false, true), Dock { composer: false, button: true });
        assert_eq!(Dock::of(true, true, false, false, true), Dock { composer: true, button: true });
        // An empty project or a carried task shows it without a side chat.
        assert_eq!(Dock::of(false, false, true, false, true), Dock { composer: true, button: false });
        assert_eq!(Dock::of(false, false, false, true, true), Dock { composer: true, button: false });
    }

    fn user(text: &str) -> Item {
        Item::User { id: "u".into(), text: text.into(), attachments: Vec::new() }
    }

    fn call(kind: ToolKind) -> Item {
        Item::Tool(ToolCall {
            id: "t".into(),
            kind,
            title: String::new(),
            status: ToolStatus::Done,
            output: String::new(),
            locations: Vec::new(),
            diff: None,
            duration: None,
            card: None,
            input: None,
            exit: None,
        })
    }

    /// A lead with no agents that edits files or runs commands works alone;
    /// one that only reads and writes its answer is answering.
    #[test]
    fn a_lead_editing_without_agents_works_alone() {
        let answering = [user("why?"), call(ToolKind::Read), Item::Assistant { id: "a".into(), text: "Because.".into() }];
        assert_eq!(phase_of(false, false, false, Column::Working, &answering), Phase::Answering);
        let building = [user("build it"), Item::Assistant { id: "a".into(), text: "On it.".into() }, call(ToolKind::Edit)];
        assert_eq!(phase_of(false, false, true, Column::Working, &building), Phase::Alone);
        assert_eq!(phase_of(false, true, true, Column::Working, &building), Phase::Underway, "handed out: its agents show");
        assert_eq!(phase_of(true, false, true, Column::Working, &building), Phase::Queued);
        assert_eq!(phase_of(false, false, false, Column::Working, &[user("go"), call(ToolKind::Search)]), Phase::Planning);
    }

    /// #300: a window behind another (whose project `PaneDeps` names) shows
    /// its own project's tasks on its board, and its box names its own
    /// project.
    #[test]
    fn a_board_behind_another_window_shows_its_own_projects_tasks() {
        let cx = gpui_test::TestAppContext::single();
        let window = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(crate::theme::ThemeId::ALL[0], cx);
            let ours = cx.new(|_| crate::agents::tests::session_in("/work/markdown-editor"));
            let theirs = cx.new(|_| crate::agents::tests::session_in("/work/minecraft-clone"));
            crate::agents::tests::install_store_with(vec![theirs, ours.clone()], cx);
            let project = |root: &str, cx: &mut App| cx.new(|cx| crate::project::Project::new(PathBuf::from(root), cx));
            let front = project("/work/minecraft-clone", cx);
            cx.set_global(PaneDeps { project: front, workspace: WeakEntity::new_invalid() });
            let own = project("/work/markdown-editor", cx);
            let window = cx
                .open_window(WindowOptions::default(), |window, cx| {
                    cx.new(|cx| AgentsPage::new(PaneDeps { project: own, workspace: WeakEntity::new_invalid() }, window, cx))
                })
                .expect("the test platform opens windows");
            (window, ours)
        });
        let (window, ours) = window;
        cx.update(|cx| {
            let page = window.read(cx).expect("the window is open");
            let cards: Vec<EntityId> = page.cards(cx).iter().map(|card| card.task.session.entity_id()).collect();
            assert_eq!(cards, vec![ours.entity_id()], "its own project's task, not the front one's");
            assert_eq!(page.new_task.read(cx).project_dir(cx), PathBuf::from("/work/markdown-editor"));
        });
    }
}
