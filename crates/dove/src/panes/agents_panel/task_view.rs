//! One task open: its chat, Plan card, requests and chat box. The agents
//! panel shows it under its header; the Agents tab's "task open" column
//! embeds it ([`Host::AgentsTab`]: no "ready to review" line, and the plan
//! links to its changes rather than to the Agents tab).
//!
//! A [`TaskView`] shows the task's own chat, or one agent's ("Click an
//! agent in the plan", [`TaskView::open_agent`]): that agent's transcript,
//! with what the plan gave it first; messages go to that agent only.
//!
//! Rewinding ("Chat · message interactions" rows 4–6) asks first, then
//! hides the message and everything after it and puts the message back in
//! the box. The files the dropped work changed go back too unless you keep
//! them. Until you send again the rewind can be undone; your next message
//! makes it final (the agent's context is cut there, then it gets the
//! message). The session holds it, so leaving the task keeps it; closing
//! the task or quitting dove undoes it. What the box holds unsent stays
//! with its task while another shows.

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use dove_agents::{Attachment, Item, NoticeLevel, Status};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    Icon, h_flex,
    input::{InputEvent, TextareaState},
    scroll::{Scrollbar, ScrollbarMode, ScrollbarThumbStyle},
    text::{TextViewMotion, TextViewState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{
    CodeRef,
    chat::{self, From, Inputs, Reply, Row},
    model_menu::{ContextCard, chat_picker},
    symbol_picker::{SymbolPicker, SymbolPickerEvent},
};
use crate::{
    agents::{AgentSession, AgentSessionEvent, PendingRewind, put_back},
    changes::edits::{FileChanges, UndoPlan, apply_undo, turn_changes, undo_plan},
    chrome::confirm::Confirm,
    kit::{Btn, Control as _, Menu, MenuEvent, MenuItem, menu_overlay, ring},
    panes::{
        PaneDeps,
        agent::{
            code_context::{Excerpt, Quote, Source},
            composer::{Composer, ComposerDeps, ComposerEvent, ContextView, Draft, TaskLook, quote_block},
        },
    },
    project::NoticeLevel as Level,
    tasks,
    theme::{Tokens, tokens, with_alpha},
    workspace::notify,
};

/// Where a task view is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Host {
    /// The Code view's agents panel.
    CodePanel,
    /// The Agents tab's open task.
    AgentsTab,
}

/// What the view tells its host.
#[derive(Clone, Debug)]
pub enum TaskViewEvent {
    /// Its header changes (an agent's chat opened or closed).
    Changed,
    /// The box's prompt is `/resume [text]` (`Some(text)`), or stopped
    /// being it: the host shows the chat history filtered by `text`.
    Resume(Option<String>),
    /// Enter on `/resume`: the host opens the chat its history highlights.
    ResumePick,
}

/// The message being edited in place.
pub(super) struct Editing {
    pub row: usize,
    pub item: usize,
    pub user: usize,
    pub input: Entity<TextareaState>,
    _subscription: Subscription,
}

/// The rewind being asked about.
pub(super) struct RewindDraft {
    pub row: usize,
    pub item: usize,
    pub user: usize,
    /// Undo the files the dropped work changed.
    pub undo_files: bool,
    pub files: Vec<FileChanges>,
}

pub struct TaskView {
    pub(super) host: Host,
    pub(super) session: Entity<AgentSession>,
    pub(super) agent: Option<Arc<str>>,
    /// The agent's transcript while its chat shows.
    agent_session: Option<Entity<AgentSession>>,
    pub(super) composer: Entity<Composer>,
    pub(super) list: ListState,
    pub(super) rows: Vec<Row>,
    pub(super) replies: HashMap<usize, Reply>,
    /// The work logs opened or folded by hand, by transcript and first
    /// item: else a log at work is open and a finished one folded.
    pub(super) logs_toggled: HashMap<(From, usize), bool>,
    /// The steps opened, by transcript and item.
    pub(super) open_steps: HashSet<(From, usize)>,
    /// The kinds opened in long logs: transcript, the log's first item, kind.
    pub(super) open_groups: HashSet<(From, usize, SharedString)>,
    /// The long logs showing every step rather than their kinds.
    pub(super) all_steps: HashSet<(From, usize)>,
    /// The text of the thoughts opened, selectable.
    pub(super) thought_texts: HashMap<(From, usize), Entity<TextViewState>>,
    /// What the box says while empty, as last set ([`Self::placeholder`]).
    placeholder: SharedString,
    /// Mermaid blocks showing their source instead of the diagram, by reply
    /// item and segment.
    pub(super) diagram_source: HashSet<(usize, usize)>,
    pub(super) hovered: Option<usize>,
    pub(super) editing: Option<Editing>,
    pub(super) rewind: Option<RewindDraft>,
    /// A message that never left (its item).
    pub(super) unsent: Option<usize>,
    pub(super) feedback: HashMap<usize, bool>,
    pub(super) more_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub(super) reply_menu: Option<usize>,
    /// The reply the box quotes ("Replying to …"): framed in the chat.
    pub(super) quoting: Option<String>,
    pub(super) step_hovered: Option<usize>,
    pub(super) step_menu: Option<usize>,
    pub(super) step_more_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// Where the plan card was painted this frame (`None`: it wasn't).
    pub(super) plan_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Whether the plan card was out of the chat's view when last painted:
    /// the pinned plan shows.
    plan_away: Rc<Cell<bool>>,
    /// A row to scroll just far enough to show in full once it is laid
    /// out (the rewind's card under its message).
    reveal_row: Rc<Cell<Option<usize>>>,
    /// The height of the bar under your hovered message, when last painted.
    pub(super) bar_height: Rc<Cell<Pixels>>,
    menu: Option<(Entity<Menu>, Subscription)>,
    symbol_picker: Option<(Entity<SymbolPicker>, Subscription)>,
    context_card: bool,
    /// The unfinished changes the stopped agents saved, read once for the
    /// card under the log of each stop (by session and first item).
    pub(super) saved: HashMap<(EntityId, usize), Vec<dove_agent::isolation::SavedChange>>,
    /// Text to send once the rewind it waits for has landed.
    queued: Option<(String, Vec<Attachment>)>,
    /// What you wrote to each agent, by task and agent: its chat shows it
    /// where the agent read it (the runtime hands it over as the lead's).
    said: HashMap<(EntityId, Arc<str>), Vec<String>>,
    /// When the next redraw for a clock is due.
    redraw_due: Cell<Option<Instant>>,
    focus_handle: FocusHandle,
    session_subscriptions: Vec<Subscription>,
    /// The editor in front, watched for its selection.
    observed_file: Option<(EntityId, Subscription)>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TaskViewEvent> for TaskView {}

impl Focusable for TaskView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.composer.focus_handle(cx)
    }
}

impl TaskView {
    pub fn new(session: Entity<AgentSession>, host: Host, window: &mut Window, cx: &mut Context<Self>) -> Self {
        tasks::init(cx);
        let cwd = session.read(cx).cwd().to_path_buf();
        let composer = cx.new(|cx| {
            Composer::for_task(ComposerDeps { cwd, agent_name: "AI".into() }, "Ask AI, or describe a task", window, cx)
        });
        let mut subscriptions = vec![cx.subscribe_in(&composer, window, Self::on_composer_event)];
        // A quote put in or taken out of the box frames its reply, or not.
        subscriptions.push(cx.observe(&composer, |this: &mut Self, composer, cx| {
            let composer = composer.read(cx);
            let quote = composer.task_look().and_then(|look| look.reply.as_ref()).map(|(_, text)| text.as_str());
            if quote != this.quoting.as_deref() {
                this.quoting = quote.map(str::to_string);
                this.list.remeasure();
                cx.notify();
            }
        }));
        // The file and lines in front are offered as a chip.
        if let Some(workspace) = cx.try_global::<PaneDeps>().and_then(|deps| deps.workspace.upgrade()) {
            subscriptions.push(cx.observe(&workspace, |this, _, cx| this.sync_selection(cx)));
        }
        let mut this = Self {
            host,
            session: session.clone(),
            agent: None,
            agent_session: None,
            composer,
            list: ListState::new(0, ListAlignment::Bottom, px(400.)),
            rows: Vec::new(),
            replies: HashMap::new(),
            logs_toggled: HashMap::new(),
            open_steps: HashSet::new(),
            open_groups: HashSet::new(),
            all_steps: HashSet::new(),
            thought_texts: HashMap::new(),
            placeholder: "Ask AI, or describe a task".into(),
            diagram_source: HashSet::new(),
            hovered: None,
            editing: None,
            rewind: None,
            unsent: None,
            feedback: HashMap::new(),
            more_bounds: Rc::default(),
            reply_menu: None,
            quoting: None,
            step_hovered: None,
            step_menu: None,
            step_more_bounds: Rc::default(),
            plan_bounds: Rc::default(),
            plan_away: Rc::default(),
            reveal_row: Rc::default(),
            bar_height: Rc::default(),
            menu: None,
            symbol_picker: None,
            context_card: false,
            saved: HashMap::new(),
            queued: None,
            said: HashMap::new(),
            redraw_due: Cell::new(None),
            focus_handle: cx.focus_handle(),
            session_subscriptions: Vec::new(),
            observed_file: None,
            _subscriptions: subscriptions,
        };
        // What is typed and not sent stays with the task when the view goes.
        this._subscriptions.push(cx.on_release(|this, cx| this.keep_draft(cx)));
        this.attach(session, window, cx);
        this
    }

    /// The task shown.
    pub fn session(&self) -> &Entity<AgentSession> {
        &self.session
    }

    /// Show another task.
    pub fn set_session(&mut self, session: Entity<AgentSession>, window: &mut Window, cx: &mut Context<Self>) {
        if self.session != session {
            self.keep_draft(cx);
            self.agent = None;
            self.agent_session = None;
            self.rewind = None;
            self.editing = None;
            self.attach(session, window, cx);
        }
    }

    /// Keep what the box holds unsent with the task shown, for when it
    /// shows again.
    fn keep_draft(&self, cx: &mut App) {
        let draft = self.composer.read(cx).draft(cx);
        let drafts = &mut cx.default_global::<Drafts>().0;
        if draft.is_empty() {
            drafts.remove(&self.session.entity_id());
        } else {
            drafts.insert(self.session.entity_id(), draft);
        }
    }

    /// The agent whose own chat shows, if one does.
    pub fn agent(&self) -> Option<&Arc<str>> {
        self.agent.as_ref()
    }

    /// The session whose items show: the task's, or the agent's.
    pub(super) fn shown(&self) -> &Entity<AgentSession> {
        self.agent_session.as_ref().unwrap_or(&self.session)
    }

    pub fn focus_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.update(cx, |composer, cx| composer.focus(window, cx));
    }

    fn attach(&mut self, session: Entity<AgentSession>, window: &mut Window, cx: &mut Context<Self>) {
        self.session = session.clone();
        self.session_subscriptions = vec![
            cx.subscribe_in(&session, window, Self::on_session_event),
            cx.observe(&session, |this, session, cx| {
                // A rewind done or undone in another view of the task.
                if this.agent.is_none() && session.read(cx).pending_rewind().is_some() != this.rows.contains(&Row::Rewound) {
                    this.rebuild(cx);
                }
                this.sync_composer(cx);
                cx.notify();
            }),
        ];
        // Keep and undo anywhere show in the plan and the file chips.
        let set = tasks::change_set(&session, cx);
        self.session_subscriptions.push(cx.observe(&set, |_, _, cx| cx.notify()));
        // "Warn me when context reaches" decides whether the chat ends on
        // the compact card: follow it as it changes.
        self.session_subscriptions.push(cx.observe_global::<crate::settings::store::Changed>(|this, cx| {
            this.rebuild(cx);
            cx.notify();
        }));
        self.replies.clear();
        self.forget_logs();
        self.diagram_source.clear();
        self.feedback.clear();
        self.rebuild(cx);
        self.list.scroll_to(ListOffset { item_ix: self.rows.len(), offset_in_item: px(0.) });
        // The box holds what this task's held when it last showed.
        let draft = cx.default_global::<Drafts>().0.remove(&session.entity_id()).unwrap_or_default();
        self.composer.update(cx, |composer, cx| composer.set_draft(draft, window, cx));
        self.sync_composer(cx);
        // The workspace may be opening this chat right now (New agent) and
        // can't be read until it is done: look at its editor after that.
        let this = cx.entity().downgrade();
        cx.defer(move |cx| {
            this.update(cx, |this, cx| this.sync_selection(cx)).ok();
        });
        cx.emit(TaskViewEvent::Changed);
        cx.notify();
    }

    /// Show `agent`'s own chat, or (`None`) the task's again.
    pub fn open_agent(&mut self, agent: Option<Arc<str>>, window: &mut Window, cx: &mut Context<Self>) {
        self.agent_session = agent.as_ref().map(|agent| {
            let name: Arc<str> = tasks::find_agent(self.session.read(cx).subagents(), agent)
                .map_or_else(|| agent.clone(), |found| Arc::from(found.name.as_str()));
            self.session.update(cx, |session, cx| session.watch_worker(&name, cx))
        });
        self.agent = agent;
        if let Some(worker) = self.agent_session.clone() {
            self.session_subscriptions.push(cx.observe(&worker, |this, _, cx| {
                this.rebuild(cx);
                this.sync_composer(cx);
                cx.notify();
            }));
        }
        self.replies.clear();
        self.forget_logs();
        self.diagram_source.clear();
        self.feedback.clear();
        self.hovered = None;
        self.rebuild(cx);
        self.sync_composer(cx);
        let placeholder = self.placeholder(cx);
        self.placeholder = placeholder.clone();
        self.composer.update(cx, |composer, cx| {
            composer.set_placeholder(placeholder, window, cx);
            composer.focus(window, cx);
        });
        cx.emit(TaskViewEvent::Changed);
        cx.notify();
    }

    /// What the box says while empty: "Ask AI, or describe a task"; in an
    /// agent's chat "Message Parser", or "Steer Parser…" while it works.
    fn placeholder(&self, cx: &App) -> SharedString {
        match &self.agent {
            Some(_) if self.agent_session.as_ref().is_some_and(|worker| worker.read(cx).is_working()) => format!("Steer {}…", self.agent_label(cx)).into(),
            Some(_) => format!("Message {}", self.agent_label(cx)).into(),
            None => "Ask AI, or describe a task".into(),
        }
    }

    /// The name of the agent whose chat shows ("Parser").
    fn agent_label(&self, cx: &App) -> String {
        self.agent
            .as_deref()
            .and_then(|agent| tasks::find_agent(self.session.read(cx).subagents(), agent))
            .map_or_else(|| "agent".to_owned(), |agent| agent.name.clone())
    }

    fn on_session_event(&mut self, _: &Entity<AgentSession>, event: &AgentSessionEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            AgentSessionEvent::TextAppended(ix) => {
                if self.agent.is_none() && self.sync_reply(*ix, cx) {
                    if let Some(row) = self.rows.iter().position(|row| *row == Row::Reply { item: *ix }) {
                        self.list.remeasure_items(row..row + 1);
                    }
                    cx.notify();
                    return;
                }
                self.rebuild(cx);
            }
            AgentSessionEvent::ItemsRemoved(range) => {
                self.forget_from(range.start);
                self.rebuild(cx);
                // A rewind landed: what waited for it goes (as Tasks at
                // once allows).
                if let Some((text, attachments)) = self.queued.take() {
                    let _ = self.session.update(cx, |session, _| session.take_composer_text());
                    crate::ai::queue::send_or_wait(&self.session, text, attachments, cx);
                }
            }
            _ => self.rebuild(cx),
        }
        let _ = window;
        cx.notify();
    }

    /// Rebuild the rows from the sessions; splice the list from the first
    /// that differs.
    pub(super) fn rebuild(&mut self, cx: &mut Context<Self>) {
        // A reopened task's finished agents: their saved work, for the
        // task's chat to show (once each; one at work arrives live).
        if self.agent.is_none() {
            let unseen: Vec<Arc<str>> = {
                let session = self.session.read(cx);
                session
                    .subagents()
                    .iter()
                    .filter(|agent| !matches!(agent.status, Status::Working | Status::NeedsYou) && session.worker_session(&agent.name).is_none())
                    .map(|agent| Arc::from(agent.name.as_str()))
                    .collect()
            };
            for name in unseen {
                self.session.update(cx, |session, cx| {
                    session.watch_worker(&name, cx);
                });
            }
        }
        let fade = TextViewMotion::default().with_stream_fade(crate::motion::duration(Duration::from_millis(180), cx));
        let shown = self.shown().clone();
        // Replies first: their markdown grows as they stream (only those
        // that changed are copied; a thought's token rebuilds too).
        let texts: Vec<(usize, String)> = shown
            .read(cx)
            .items()
            .iter()
            .enumerate()
            .filter_map(|(ix, item)| match item {
                Item::Assistant { text, .. } if !text.trim().is_empty() && self.replies.get(&ix).is_none_or(|reply| !reply.shows(text)) => Some((ix, text.clone())),
                _ => None,
            })
            .collect();
        for (ix, text) in texts {
            self.replies.entry(ix).or_default().sync(&text, &fade, cx);
        }
        let rows = {
            let session = self.session.read(cx);
            let shown_session = shown.read(cx);
            let task = self.agent.is_none();
            let agents: Vec<(&[Item], &[SystemTime], bool)> = if task {
                session
                    .subagents()
                    .iter()
                    .map(|agent| match session.worker_session(&agent.name) {
                        Some(worker) => {
                            let worker = worker.read(cx);
                            (worker.items(), worker.times(), matches!(agent.status, Status::Working | Status::NeedsYou))
                        }
                        None => (&[][..], &[][..], false),
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let agent = self.agent.as_deref().and_then(|agent| tasks::find_agent(session.subagents(), agent));
            let brief =
                agent.map(|agent| SharedString::from(format!("From the plan: {}", chat::lowercase_first(&chat::preview(&agent.task, 160)))));
            let said = agent
                .and_then(|agent| self.said.get(&(self.session.entity_id(), Arc::from(agent.name.as_str()))))
                .map_or(&[][..], Vec::as_slice);
            chat::build(&Inputs {
                items: shown_session.items(),
                times: shown_session.times(),
                // Waiting on you (a request, a guard's pause), it isn't
                // writing anything: its card shows, not the skeleton.
                working: turn_runs(shown_session) && !shown_session.needs_you(),
                task,
                agents,
                context: session.usage().context_used.unwrap_or(0.),
                rewound_from: session.pending_rewind().filter(|_| task).map(|rewind| rewind.item),
                brief,
                said,
                now: SystemTime::now(),
            })
        };
        let was_unsent = self.unsent;
        self.unsent = unsent(shown.read(cx));
        // A message that never left says why under it ("Not sent · no
        // connection"): the error that ended its turn doesn't show again.
        let unsent_at = self.unsent;
        let items = shown.read(cx).items();
        let mut rows = rows;
        rows.retain(|row| {
            !matches!(row, Row::Notice(ix) if unsent_at.is_some_and(|user| *ix > user)
                && matches!(items.get(*ix), Some(Item::Notice { level: NoticeLevel::Error, .. })))
        });
        let first_change = self.rows.iter().zip(&rows).position(|(old, new)| old != new).unwrap_or(self.rows.len().min(rows.len()));
        let old_len = self.rows.len();
        self.rows = rows;
        if first_change < old_len || first_change < self.rows.len() {
            self.list.splice(first_change..old_len, self.rows.len() - first_change);
        }
        // The same row grows or loses its "Not sent" line.
        if was_unsent != self.unsent {
            for (at, row) in self.rows.iter().enumerate() {
                if matches!(row, Row::User { item, .. } if Some(*item) == was_unsent || Some(*item) == self.unsent) {
                    self.list.remeasure_items(at..at + 1);
                }
            }
        }
        // The last row may have changed its height (a reply that streams),
        // and so may the live row (thinking that streams, with the compact
        // card under it).
        let live = self.rows.iter().rposition(|row| matches!(row, Row::Log { live: true, .. }));
        for at in [self.rows.len().checked_sub(1), live].into_iter().flatten() {
            self.list.remeasure_items(at..at + 1);
        }
    }

    /// Bring reply `item`'s segments up to its text; false when it is not a
    /// reply the rows already show.
    fn sync_reply(&mut self, item: usize, cx: &mut Context<Self>) -> bool {
        let Some(Item::Assistant { text, .. }) = self.session.read(cx).items().get(item).cloned() else { return false };
        if !self.replies.contains_key(&item) {
            return false;
        }
        let fade = TextViewMotion::default().with_stream_fade(crate::motion::duration(Duration::from_millis(180), cx));
        self.replies.entry(item).or_default().sync(&text, &fade, cx);
        true
    }

    /// Tell the chat box what the task stands at.
    fn sync_composer(&mut self, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        // An agent's own chat: Stop while that agent works (it stops the
        // agent, not the task), and a message there goes to it. A turn
        // waiting to retry a provider is still at work: Stop ends it.
        let busy = match &self.agent_session {
            Some(worker) => worker.read(cx).is_working(),
            None => turn_runs(session),
        };
        let usage = session.usage();
        // Rewound, not yet final: the share the rewind keeps (15832 state 5).
        let rewound = session.pending_rewind().filter(|_| self.agent.is_none()).map(|rewind| rewind.item);
        let context = usage.context_used.or_else(|| Some(usage.context_tokens? as f32 / usage.context_window?.max(1) as f32)).map(|used| {
            let shown = rewound.map_or(used, |from| context_after(session.items(), from, used));
            ContextView {
                used: shown.clamp(0., 1.),
                tokens: usage.context_tokens.map(|tokens| if used > 0. { (tokens as f32 * shown / used).round() as u64 } else { tokens }),
                window: usage.context_window,
                breakdown: usage.context_breakdown,
                compact_at: usage.compact_at,
            }
        });
        // An agent's own chat shows the model it runs on, not the lead's;
        // nothing picks an agent's model, so there the pill only says it.
        let model_fixed = self.agent.is_some();
        let agent = self.agent.as_deref().and_then(|agent| tasks::find_agent(session.subagents(), agent));
        let agent_model = agent.and_then(|agent| {
            agent.model.clone().or_else(|| session.worker_session(&agent.name).and_then(|worker| worker.read(cx).models().0.clone()))
        });
        let model = model_label(agent_model.as_deref().or(session.models().0.as_deref()).or(tasks::default_model(cx).as_deref()), cx);
        let permission = tasks::permission(&self.session, cx);
        let compacting = session.compacting().is_some();
        self.composer.update(cx, |composer, cx| {
            let reply = composer.task_look().and_then(|look| look.reply.clone());
            composer.set_task_look(TaskLook { permission, model, model_fixed, reply, flow: None }, cx);
            composer.set_busy(busy, cx);
            composer.set_compacting(compacting, cx);
            composer.set_context(context, cx);
        });
    }

    /// Offer the file and lines selected in the editor as a chip, and watch
    /// the editor in front so a new selection shows as it is made.
    fn sync_selection(&mut self, cx: &mut Context<Self>) {
        let Some(workspace) = cx.try_global::<PaneDeps>().and_then(|deps| deps.workspace.upgrade()) else { return };
        let file = workspace.read(cx).active_file();
        if self.observed_file.as_ref().map(|(id, _)| *id) != file.as_ref().map(|file| file.entity_id()) {
            self.observed_file = file.as_ref().map(|file| (file.entity_id(), cx.observe(file, |this, _, cx| this.sync_selection(cx))));
        }
        let pinned: Vec<crate::panes::agent::composer::PinnedChip> = file
            .and_then(|file| file.read(cx).selection_ref(cx))
            .map(|code| crate::panes::agent::composer::PinnedChip { path: code.path, lines: code.lines })
            .into_iter()
            .collect();
        self.composer.update(cx, |composer, cx| composer.set_pinned(pinned, cx));
    }

    fn on_composer_event(&mut self, _: &Entity<Composer>, event: &ComposerEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            ComposerEvent::Submit { text, attachments, steer } => {
                let (text, attachments) = (text.clone(), attachments.clone());
                if let Some(agent) = self.agent.clone() {
                    self.message_agent_with(agent, text, attachments, cx);
                } else if *steer {
                    self.session.update(cx, |session, cx| session.steer(text, attachments, cx));
                } else {
                    self.send(text, attachments, window, cx);
                }
            }
            ComposerEvent::Stop { ask } => match self.agent.clone() {
                Some(agent) => {
                    let name = tasks::find_agent(self.session.read(cx).subagents(), &agent).map_or(agent, |found| Arc::from(found.name.as_str()));
                    let question = ask.then(|| (format!("Stop {name}?"), "It stops where it is. What it changed is kept."));
                    let session = self.session.clone();
                    confirm_stop(question, window, cx, move |cx| {
                        session.update(cx, |session, cx| {
                            session.command(dove_agents::Command::StopWorker { name, reason: "The user pressed Stop in this agent's chat.".into() }, cx);
                        });
                    });
                }
                None => self.stop_task(*ask, window, cx),
            },
            // The runtime lets a call waiting on the task run once Always
            // allow allows it; a guard's pause or a question still waits.
            ComposerEvent::PermissionPicked(permission) => tasks::set_permission(&self.session, *permission, cx),
            ComposerEvent::AddContext => self.open_context_menu(window, cx),
            ComposerEvent::ContextDetails => {
                self.context_card = !self.context_card;
                cx.notify();
            }
            ComposerEvent::ModelPicker => self.open_model_menu(window, cx),
            ComposerEvent::ChangeDefaultPermission => window.dispatch_action(Box::new(crate::actions::OpenProvidersSettings), cx),
            ComposerEvent::Compact => self.compact(cx),
            ComposerEvent::Resume(query) => cx.emit(TaskViewEvent::Resume(query.clone())),
            ComposerEvent::ResumePick => cx.emit(TaskViewEvent::ResumePick),
            _ => {}
        }
    }

    /// Stop the task: its turn and every agent under it. It asks first when
    /// agents are at work or Esc asked for it (`ask`), so a key meant for
    /// something else never ends work; Stop clicked on a task working alone
    /// stops at once.
    fn stop_task(&mut self, ask: bool, window: &mut Window, cx: &mut Context<Self>) {
        let working = self.session.read(cx).subagents().iter().filter(|agent| crate::agents::is_running(&agent.status)).count();
        let session = self.session.clone();
        confirm_stop(stop_question(working, ask), window, cx, move |cx| session.update(cx, |session, cx| session.cancel(cx)));
    }

    /// Send `text` to the task, making a pending rewind final first.
    pub fn send(&mut self, text: String, attachments: Vec<Attachment>, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(rewind) = self.session.update(cx, |session, cx| session.set_pending_rewind(None, cx)) {
            self.queued = Some((text, attachments));
            self.session.update(cx, |session, cx| session.rewind(rewind.user, rewind.files_undone, cx));
            self.rebuild(cx);
            cx.notify();
            return;
        }
        crate::ai::queue::send_or_wait(&self.session, text, attachments, cx);
        self.list.scroll_to(ListOffset { item_ix: self.rows.len(), offset_in_item: px(0.) });
    }

    /// Write to agent `agent` of the task, as the lead: it reads it at its
    /// next step.
    pub fn message_agent(&mut self, agent: Arc<str>, text: String, _: &mut Window, cx: &mut Context<Self>) {
        self.message_agent_with(agent, text, Vec::new(), cx);
    }

    fn message_agent_with(&mut self, agent: Arc<str>, text: String, attachments: Vec<Attachment>, cx: &mut Context<Self>) {
        let name = tasks::find_agent(self.session.read(cx).subagents(), &agent).map_or(agent, |found| Arc::from(found.name.as_str()));
        self.said.entry((self.session.entity_id(), name.clone())).or_default().push(text.clone());
        self.session.update(cx, |session, cx| {
            session.command(dove_agents::Command::Message { to: name, text, attachments }, cx);
        });
    }

    /// "Continue", "Try again": the chat shown goes on where it stopped. In
    /// an agent's own chat that agent does: the lead writes to it.
    pub(super) fn go_on(&mut self, cx: &mut Context<Self>) {
        let text = tasks::GO_ON.to_string();
        match self.agent.clone() {
            Some(agent) => self.message_agent_with(agent, text, Vec::new(), cx),
            None => crate::ai::queue::send_or_wait(&self.session, text, Vec::new(), cx),
        }
    }

    /// Put `code` in the chat box.
    pub fn add_context(&mut self, code: Vec<CodeRef>, window: &mut Window, cx: &mut Context<Self>) {
        add_code(&self.composer, code, window, cx);
    }

    // The chat's actions.

    pub(super) fn hover_row(&mut self, ix: usize, hovered: bool, cx: &mut Context<Self>) {
        let now = if hovered { Some(ix) } else if self.hovered == Some(ix) { None } else { self.hovered };
        if now == self.hovered || self.reply_menu.is_some() {
            return;
        }
        for row in [self.hovered, now].into_iter().flatten() {
            if row < self.rows.len() {
                self.list.remeasure_items(row..row + 1);
            }
        }
        self.hovered = now;
        cx.notify();
    }

    /// What was opened and folded in the logs shown: another chat shows.
    fn forget_logs(&mut self) {
        self.logs_toggled.clear();
        self.open_steps.clear();
        self.open_groups.clear();
        self.all_steps.clear();
        self.thought_texts.clear();
    }

    /// The items from `start` on went (a rewind, a retry): what was opened
    /// or marked on them goes too, or it would land on what takes their
    /// place. In an agent's chat they aren't the items shown.
    fn forget_from(&mut self, start: usize) {
        self.replies.retain(|item, _| *item < start);
        if self.agent.is_some() {
            return;
        }
        let kept = |from: &From, item: usize| *from != From::Shown || item < start;
        self.logs_toggled.retain(|(from, item), _| kept(from, *item));
        self.open_steps.retain(|(from, item)| kept(from, *item));
        self.open_groups.retain(|(from, item, _)| kept(from, *item));
        self.all_steps.retain(|(from, item)| kept(from, *item));
        self.thought_texts.retain(|(from, item), _| kept(from, *item));
        self.diagram_source.retain(|(item, _)| *item < start);
        self.feedback.retain(|item, _| *item < start);
    }

    /// Show a mermaid block's source, or its diagram again.
    pub(super) fn toggle_diagram_source(&mut self, row: usize, key: (usize, usize), cx: &mut Context<Self>) {
        if !self.diagram_source.remove(&key) {
            self.diagram_source.insert(key);
        }
        if row < self.rows.len() {
            self.list.remeasure_items(row..row + 1);
        }
        cx.notify();
    }

    /// Why a message never left: the error that ended its turn.
    pub(super) fn unsent_reason(&self, cx: &App) -> String {
        let items = self.shown().read(cx).items();
        let error = items.iter().rev().find_map(|item| match item {
            Item::Notice { level: NoticeLevel::Error, text, .. } => Some(text.to_lowercase()),
            _ => None,
        });
        match error {
            Some(text) if text.contains("connect") || text.contains("network") || text.contains("dns") || text.contains("timed out") => {
                "no connection".into()
            }
            Some(text) => chat::preview(&text, 40),
            None => "it didn't reach the agent".into(),
        }
    }

    /// Edit message `item` in place.
    pub(super) fn start_editing(&mut self, item: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.shown().read(cx).items().get(item).and_then(draft_of).map(|message| message.text) else {
            return;
        };
        let Some(row) = self.rows.iter().position(|row| matches!(row, Row::User { item: at, .. } if *at == item)) else { return };
        let Some(Row::User { user, .. }) = self.rows.get(row).cloned() else { return };
        let input = cx.new(|cx| TextareaState::new(window, cx).auto_grow(1, 8));
        input.update(cx, |input, cx| {
            input.set_value(text, window, cx);
            input.focus(window, cx);
        });
        let subscription = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { secondary: true, .. } = event {
                this.save_edit(window, cx);
            }
        });
        self.editing = Some(Editing { row, item, user, input, _subscription: subscription });
        self.list.remeasure();
        cx.notify();
    }

    pub(super) fn stop_editing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing = None;
        self.list.remeasure();
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// Save and resend: a rewind to the message, then the edited text.
    pub(super) fn save_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = self.editing.take() else { return };
        let text = editing.input.read(cx).value().trim().to_string();
        self.list.remeasure();
        if text.is_empty() {
            cx.notify();
            return;
        }
        // It goes as it went: after the passage it replied to, with what
        // was attached to it.
        let sent = self.session.read(cx).items().get(editing.item).and_then(draft_of).unwrap_or_default();
        let text = replying(sent.reply.as_ref().map(|(_, passage)| passage.as_str()), text);
        self.session.update(cx, |session, cx| session.set_pending_rewind(None, cx));
        self.cancel_if_working(cx);
        self.queued = Some((text, sent.attachments));
        self.session.update(cx, |session, cx| session.rewind(editing.user, false, cx));
        self.focus_composer(window, cx);
        cx.notify();
    }

    fn cancel_if_working(&mut self, cx: &mut Context<Self>) {
        if self.session.read(cx).is_working() {
            self.session.update(cx, |session, cx| session.cancel(cx));
        }
    }

    /// Ask before rewinding to before message `item`.
    pub(super) fn ask_rewind(&mut self, item: usize, user: usize, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.rows.iter().position(|row| matches!(row, Row::User { item: at, .. } if *at == item)) else { return };
        let session = self.session.read(cx);
        let mut files = turn_changes(session.items(), item..session.items().len(), session.worker_edits(), session.cwd());
        // A file the user wrote over (an undone line) counts what is in it.
        if let Some(set) = crate::changes::sessions::existing(&self.session, cx) {
            set.read(cx).recount(&mut files, item..session.items().len(), cx);
        }
        self.rewind = Some(RewindDraft { row, item, user, undo_files: !files.is_empty(), files });
        self.hovered = None;
        // The message stays where it rests and its card opens under it
        // (15832 state 4): the chat is held at the offset it shows (at its
        // end, a bottom-aligned list would push the message up by the
        // card's height), less the hover bar the card replaces (at the end
        // that bar pushed the message up by its height and the 12px gap),
        // and once the card is laid out it scrolls only as far as needed
        // to show it in full (the list's own reveal puts a row it starts
        // in at the top).
        let mut shown = (-self.list.scroll_px_offset_for_scrollbar().y).min(self.list.max_offset_for_scrollbar().y);
        if self.list.is_scrolled_to_end().unwrap_or(false) {
            shown = (shown - self.bar_height.get() - px(12.)).max(px(0.));
        }
        self.list.scroll_to(ListOffset { item_ix: 0, offset_in_item: px(0.) });
        self.list.scroll_by(shown);
        self.list.remeasure_items(row..row + 1);
        self.reveal_row.set(Some(row));
        cx.notify();
    }

    /// The rewind's card: what goes, the context after, and the files.
    pub(super) fn render_rewind_confirm(&self, t: &Tokens, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(draft) = &self.rewind else { return div().into_any_element() };
        let session = self.session.read(cx);
        let items = session.items();
        let replies = items[draft.item..].iter().filter(|item| matches!(item, Item::Assistant { .. })).count();
        let agents: Vec<&str> = session.subagents().iter().map(|agent| agent.name.as_str()).fold(Vec::new(), |mut seen, label| {
            if !seen.contains(&label) {
                seen.push(label);
            }
            seen
        });
        let has_plan = items[draft.item..].iter().any(|item| matches!(item, Item::Plan { .. }));
        let mut gone = vec![match replies {
            0 => "no replies".to_string(),
            1 => "1 reply".to_string(),
            n => format!("{n} replies"),
        }];
        if has_plan {
            gone.push("the plan".into());
        }
        if !agents.is_empty() {
            gone.push(format!("the work of {}", join_and(&agents)));
        }
        let detail = format!(
            "This message and everything after it is removed: {}. Your message goes back in the box so you can change it.",
            join_and(&gone.iter().map(String::as_str).collect::<Vec<_>>())
        );
        let used = session.usage().context_used.unwrap_or(0.);
        let after = context_after(items, draft.item, used);
        let (added, removed) = draft.files.iter().fold((0, 0), |(a, r), file| (a + file.added, r + file.removed));
        let files_label = format!("{} {} · +{added} −{removed}", draft.files.len(), if draft.files.len() == 1 { "file" } else { "files" });
        let option = |id: &'static str, label: &'static str, selected: bool, detail: Option<String>, undo: bool| {
            h_flex()
                .id(id)
                .control(accesskit::Role::RadioButton, match &detail { Some(detail) => format!("{label}, {detail}"), None => label.to_owned() }, t)
                .aria_toggled(if selected { accesskit::Toggled::True } else { accesskit::Toggled::False })
                .w_full()
                .gap(px(8.))
                .py(px(6.))
                .px(px(8.))
                .rounded(px(7.))
                .when(selected, |this| this.bg(t.veil(0x0f)))
                .cursor_pointer()
                .child(
                    div()
                        .flex_none()
                        .size(px(14.))
                        .rounded_full()
                        .border(px(1.5))
                        .border_color(if selected { t.blue } else { t.text_muted })
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(selected, |this| this.child(div().size(px(7.)).rounded_full().bg(t.blue))),
                )
                .child(div().text_size(px(12.5)).text_color(t.text).child(label))
                .child(div().flex_1())
                .children(detail.map(|detail| div().text_size(px(11.5)).text_color(t.text_muted).child(SharedString::from(detail))))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    if let Some(draft) = &mut this.rewind {
                        draft.undo_files = undo;
                    }
                    cx.notify();
                }))
        };
        v_flex()
            .w_full()
            .gap(px(8.))
            .py(px(11.))
            .px(px(12.))
            .rounded(px(10.))
            .bg(t.raised_bg)
            .border_1()
            .border_color(with_alpha(t.yellow, 0x73))
            .shadow(vec![t.drop_shadow(8., 24., 0x80)])
            .child(
                h_flex()
                    .gap(px(7.))
                    .child(Icon::new(IconName::Undo2).size(px(11.)).text_color(t.yellow))
                    .child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).text_color(t.text).child("Go back to before this message?")),
            )
            .child(div().text_size(px(12.)).line_height(px(17.)).text_color(t.text_secondary).child(SharedString::from(detail)))
            .child(
                h_flex()
                    .w_full()
                    .gap(px(6.))
                    .py(px(6.))
                    .px(px(8.))
                    .rounded(px(7.))
                    .bg(t.shade(0x33))
                    .child(ring(14., 1.75, used, t.text, t))
                    .child(div().text_size(px(12.)).text_color(t.text_secondary).child("Context"))
                    .child(div().text_size(px(12.)).text_color(t.text_muted).child(SharedString::from(format!("{}%", (used * 100.).round() as u32))))
                    .child(Icon::new(IconName::ArrowRight).size(px(13.)).text_color(t.text_muted))
                    .child(ring(14., 1.75, after, t.text, t))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t.text)
                            .child(SharedString::from(format!("{}%", (after * 100.).round() as u32))),
                    ),
            )
            .when(!draft.files.is_empty(), |this| {
                this.child(
                    v_flex()
                        .w_full()
                        .gap(px(2.))
                        .child(div().text_size(px(11.5)).font_weight(FontWeight::MEDIUM).text_color(t.text_muted).child("Files they changed"))
                        .child(option("rewind-undo-files", "Undo them too", draft.undo_files, Some(files_label), true))
                        .child(option("rewind-keep-files", "Keep them as they are", !draft.undo_files, None, false)),
                )
            })
            .child(
                h_flex()
                    .w_full()
                    .gap(px(8.))
                    .child(div().flex_1())
                    .child(Btn::new("rewind-cancel", "Cancel").on_click(cx.listener(|this, _, _, cx| {
                        this.rewind = None;
                        this.list.remeasure();
                        cx.notify();
                    })))
                    .child(rewind_button(t).on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.do_rewind(window, cx)))),
            )
            .into_any_element()
    }

    /// Rewind as asked: the files back (unless kept), the message back in
    /// the box, the rest hidden until the next send makes it final.
    fn do_rewind(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.rewind.as_ref() else { return };
        if !draft.undo_files {
            let files_undone = draft.files.is_empty();
            self.rewound(Vec::new(), files_undone, window, cx);
            return;
        }
        let view = cx.entity().downgrade();
        undo_files(&draft.files, window, cx, move |restored, files_undone, window, cx| {
            let _ = view.update(cx, |this, cx| this.rewound(restored, files_undone, window, cx));
        });
    }

    /// [`Self::do_rewind`] once the files are as asked.
    fn rewound(&mut self, restored: Vec<(PathBuf, Option<String>)>, files_undone: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.rewind.take() else { return };
        self.cancel_if_working(cx);
        let message = self.session.read(cx).items().get(draft.item).and_then(draft_of).unwrap_or_default();
        let rewind = PendingRewind { item: draft.item, user: draft.user, restored, files_undone };
        self.session.update(cx, |session, cx| session.set_pending_rewind(Some(rewind), cx));
        self.composer.update(cx, |composer, cx| {
            composer.set_draft(message, window, cx);
            composer.focus(window, cx);
        });
        self.rebuild(cx);
        self.sync_composer(cx);
        self.list.remeasure();
        cx.notify();
    }

    /// Undo a rewind not yet made final: the files as the agents left them,
    /// the chat whole again.
    pub(super) fn undo_rewind(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rewind) = self.session.update(cx, |session, cx| session.set_pending_rewind(None, cx)) else { return };
        for error in put_back(&rewind.restored) {
            notify(window, cx, Level::Error, error);
        }
        self.composer.update(cx, |composer, cx| {
            composer.set_draft(Draft::default(), window, cx);
            composer.focus(window, cx);
        });
        self.rebuild(cx);
        self.sync_composer(cx);
        self.list.remeasure();
        cx.notify();
    }

    /// Retry a message that never left: rewind to it, send it again as it
    /// went, with its attachments and the passage it replied to.
    pub(super) fn resend(&mut self, item: usize, _: &mut Window, cx: &mut Context<Self>) {
        let Some(user) = self.user_index(item) else { return };
        let Some(Item::User { text, attachments, .. }) = self.session.read(cx).items().get(item).cloned() else { return };
        self.queued = Some((text, attachments));
        self.session.update(cx, |session, cx| session.rewind(user, false, cx));
    }

    /// Edit a message that never left: rewind to it, it back in the box.
    pub(super) fn take_back(&mut self, item: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(user) = self.user_index(item) else { return };
        let Some(message) = self.session.read(cx).items().get(item).and_then(draft_of) else { return };
        self.session.update(cx, |session, cx| session.rewind(user, false, cx));
        self.composer.update(cx, |composer, cx| {
            composer.set_draft(message, window, cx);
            composer.focus(window, cx);
        });
    }

    fn user_index(&self, item: usize) -> Option<usize> {
        self.rows.iter().find_map(|row| match row {
            Row::User { item: at, user } if *at == item => Some(*user),
            _ => None,
        })
    }

    /// Quote reply text above the box: the next message answers it.
    pub(super) fn reply_to(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        // "“I split it into 4 steps and…”" (15832).
        let preview = SharedString::from(chat::preview(text, 27));
        let text = text.to_string();
        self.composer.update(cx, |composer, cx| composer.set_reply(Some((preview, text)), window, cx));
    }

    /// "Rewind to here": drop what came after reply `item`.
    pub(super) fn rewind_after(&mut self, item: usize, window: &mut Window, cx: &mut Context<Self>) {
        let next = self.rows.iter().find_map(|row| match row {
            Row::User { item: at, user } if *at > item => Some((*at, *user)),
            _ => None,
        });
        match next {
            Some((at, user)) => self.ask_rewind(at, user, window, cx),
            None => notify(window, cx, Level::Info, "Nothing came after this reply"),
        }
    }

    /// Retry reply `item`: rewind to the message it answered, the files its
    /// attempt changed put back as Rewind's "Undo them too" does, and send
    /// that message again: the new attempt starts from the same files.
    pub(super) fn retry(&mut self, item: usize, window: &mut Window, cx: &mut Context<Self>) {
        let before = self.rows.iter().rev().find_map(|row| match row {
            Row::User { item: at, user } if *at < item => Some((*at, *user)),
            _ => None,
        });
        let Some((at, user)) = before else { return };
        let Some(Item::User { text, attachments, .. }) = self.session.read(cx).items().get(at).cloned() else { return };
        let files = {
            let session = self.session.read(cx);
            turn_changes(session.items(), at..session.items().len(), session.worker_edits(), session.cwd())
        };
        let view = cx.entity().downgrade();
        undo_files(&files, window, cx, move |_, files_undone, _, cx| {
            let _ = view.update(cx, |this, cx| {
                this.cancel_if_working(cx);
                this.queued = Some((text, attachments));
                this.session.update(cx, |session, cx| session.rewind(user, files_undone, cx));
            });
        });
    }

    /// The reply's ⋯: Copy as Markdown, Quote in reply, Branch into a new
    /// task, Good answer, Report a problem.
    pub(super) fn open_reply_menu(&mut self, item: usize, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.shown().read(cx).items().get(item).and_then(chat::item_text).unwrap_or_default().to_string();
        let weak = cx.weak_entity();
        let (copy, quote, branch) = (text.clone(), text.clone(), weak.clone());
        let (good, bad) = (weak.clone(), weak.clone());
        let quote_view = weak.clone();
        let items = vec![
            MenuItem::new("Copy as Markdown").icon(IconName::Copy).on_select(move |_, cx| cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))),
            MenuItem::new("Quote in reply").icon(IconName::Reply).on_select(move |window, cx| {
                quote_view.update(cx, |this, cx| this.reply_to(&quote, window, cx)).ok();
            }),
            MenuItem::new("Branch into a new task").icon(IconName::GitFork).detail("keeps this chat").on_select(move |window, cx| {
                branch.update(cx, |this, cx| this.branch(item, window, cx)).ok();
            }),
            MenuItem::separator(),
            MenuItem::new("Good answer").icon(IconName::Check).on_select(move |window, cx| {
                good.update(cx, |this, cx| this.give_feedback(item, true, window, cx)).ok();
            }),
            MenuItem::new("Report a problem").icon(IconName::TriangleAlert).on_select(move |window, cx| {
                bad.update(cx, |this, cx| this.give_feedback(item, false, window, cx)).ok();
            }),
        ];
        // Its top-right corner 10px under the ⋯ (15832).
        let anchor = self.more_bounds.get();
        let menu = cx.new(|cx| Menu::new(items, point(anchor.right(), anchor.bottom() + px(10.)), Anchor::TopRight, window, cx).width(270.));
        self.open_menu(menu, window, cx);
        self.reply_menu = Some(item);
    }

    /// A new task that goes on from here: it gets the chat shown up to
    /// reply `item`; this one stays as it is.
    fn branch(&mut self, item: usize, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let items = self.shown().read(cx).items();
        let transcript: Vec<String> = items[..=item.min(items.len().saturating_sub(1))]
            .iter()
            .filter_map(|entry| match entry {
                Item::User { text, .. } if !crate::panes::agent::turns::is_injected(text) => Some(format!("**You:** {text}")),
                Item::Assistant { text, .. } if !text.trim().is_empty() => Some(format!("**AI:** {text}")),
                _ => None,
            })
            .collect();
        let prompt = format!(
            "This task branches off \"{}\". Here is that conversation so far; carry on from its end and wait for my next message.\n\n{}",
            session.title(),
            transcript.join("\n\n")
        );
        let options = tasks::StartOptions { permission: tasks::permission(&self.session, cx), model: session.models().0.clone() };
        if let Some(branch) = tasks::start(prompt, Vec::new(), options, window, cx) {
            super::open_task(branch, window, cx);
        }
    }

    /// Mark reply `item` good or report it; kept with the agent's other
    /// files (`feedback.jsonl`), so the answers can be looked at later.
    fn give_feedback(&mut self, item: usize, good: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.feedback.insert(item, good);
        // The reply is the chat shown's (an agent's own); the chat is the task.
        let (session, shown) = (self.session.read(cx), self.shown().read(cx));
        let entry = serde_json::json!({
            "chat": session.session_id().map(|id| id.to_string()),
            "item": shown.items().get(item).map(|item| item.id().to_string()),
            "verdict": if good { "good" } else { "problem" },
            "text": shown.items().get(item).and_then(chat::item_text),
            "model": shown.models().0.as_deref().or(session.models().0.as_deref()),
        });
        let saved = dove_agents::native::agent_dir().map(|dir| {
            use std::io::Write as _;
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("feedback.jsonl"))
                .and_then(|mut file| writeln!(file, "{entry}"))
        });
        let text = match saved {
            Some(Ok(())) if good => "Marked as a good answer",
            Some(Ok(())) => "Reported; saved with the agent's feedback",
            _ => "Couldn't save the feedback",
        };
        notify(window, cx, Level::Info, text);
        cx.notify();
    }

    pub(super) fn open_menu(&mut self, menu: Entity<Menu>, window: &mut Window, cx: &mut Context<Self>) {
        let subscription = cx.subscribe_in(&menu, window, |this, _, event: &MenuEvent, _, cx| {
            if let MenuEvent::Dismissed = event {
                this.menu = None;
                this.reply_menu = None;
                this.step_menu = None;
                cx.notify();
            }
        });
        self.menu = Some((menu, subscription));
        cx.notify();
    }

    /// "+ Context": everything that can be attached.
    fn open_context_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.weak_entity();
        let symbols: Rc<dyn Fn(&mut Window, &mut App)> = Rc::new(move |window, cx| {
            let _ = this.update(cx, |this, cx| this.open_symbol_picker(window, cx));
        });
        let mut items = context_items(&self.composer, symbols, cx);
        let session = self.session.clone();
        let pick: super::flow_pick::OnPick = Rc::new(move |flow, _, cx| {
            if let Some(flow) = flow {
                session.update(cx, |session, cx| session.set_flow(flow, cx));
            }
        });
        let current = self.session.read(cx).flow().map(|flow| flow.id.clone());
        items.push(MenuItem::separator());
        items.push(super::flow_pick::flow_row(current.as_deref(), None, pick, cx));
        let anchor = self.composer.read(cx).add_anchor();
        let menu = cx.new(|cx| Menu::new(items, point(anchor.left() - px(87.), anchor.top() - px(8.)), Anchor::BottomLeft, window, cx));
        self.open_menu(menu, window, cx);
    }

    /// "+ Context › Symbols…": the picker over the box.
    fn open_symbol_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let anchor = self.composer.read(cx).add_anchor();
        let picker = cx.new(|cx| SymbolPicker::new(anchor, window, cx));
        let subscription = cx.subscribe_in(&picker, window, |this, _, event: &SymbolPickerEvent, window, cx| {
            if let SymbolPickerEvent::Picked(quote) = event {
                this.add_quote(quote.clone(), window, cx);
            }
            this.symbol_picker = None;
            this.composer.update(cx, |composer, cx| composer.focus(window, cx));
            cx.notify();
        });
        self.symbol_picker = Some((picker, subscription));
        cx.notify();
    }

    /// Put `quote` (a terminal's output, the problems, a symbol) in the box.
    pub(super) fn add_quote(&mut self, quote: Quote, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.update(cx, |composer, cx| {
            composer.attach_lines(quote, window, cx);
            composer.focus(window, cx);
        });
    }

    pub(super) fn open_model_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.session.read(cx).models().0.clone().or_else(|| tasks::default_model(cx));
        let effort = self.session.read(cx).effort().and_then(|effort| effort.level.clone());
        let anchor = self.composer.read(cx).model_anchor();
        let session = self.session.clone();
        let set_effort = move |level, _: &mut Window, cx: &mut App| {
            session.update(cx, |session, cx| session.command(dove_agents::Command::SetThinking { level: Some(level) }, cx));
        };
        let this = cx.weak_entity();
        chat_picker(format!("task-model-{}", cx.entity_id()), current, effort, anchor, set_effort).open(window, cx, move |model, _, window, cx| {
            let _ = this.update(cx, |this, cx| {
                this.session.update(cx, |session, cx| session.set_model(model, cx));
                this.sync_composer(cx);
                this.focus_composer(window, cx);
                cx.notify();
            });
        });
    }

    pub(super) fn redraw_in(&self, after: Duration, cx: &mut Context<Self>) {
        let at = Instant::now() + after;
        if self.redraw_due.get().is_some_and(|due| due <= at && due > Instant::now()) {
            return;
        }
        self.redraw_due.set(Some(at));
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(after).await;
            this.update(cx, |this, cx| {
                this.redraw_due.set(None);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn compact(&mut self, cx: &mut Context<Self>) {
        self.session.update(cx, |session, cx| session.compact(cx));
    }

    /// A new task that takes this one's plan and changed files, so this
    /// one's context can end here.
    pub(super) fn continue_in_new_task(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let rows = tasks::plan_rows(session.items(), session.subagents());
        let plan: Vec<String> = rows
            .iter()
            .map(|row| format!("- [{}] {}", if row.status == dove_agents::PlanStatus::Done { "x" } else { " " }, row.text))
            .collect();
        let files: Vec<String> = session.work().files().iter().map(|file| format!("- `{}`", file.path.display())).collect();
        let prompt = format!(
            "Continue the task \"{}\" in a fresh context.\n\nThe plan so far:\n{}\n\nFiles it changed:\n{}\n\nPick up the next open step.",
            session.title(),
            plan.join("\n"),
            files.join("\n")
        );
        let options = tasks::StartOptions { permission: tasks::permission(&self.session, cx), model: session.models().0.clone() };
        if let Some(next) = tasks::start(prompt, Vec::new(), options, window, cx) {
            super::open_task(next, window, cx);
        }
    }

    pub(super) fn pause_all(&mut self, cx: &mut Context<Self>) {
        tasks::pause(&self.session, None, cx);
        cx.notify();
    }

    /// "Resume all": what you paused goes on, and what dove's closing cut
    /// off is taken up again.
    pub(super) fn resume_all(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.session.read(cx).status(), Status::Interrupted) {
            self.session.update(cx, |session, cx| session.command(dove_agents::Command::Resume, cx));
        }
        tasks::resume(&self.session, None, cx);
        cx.notify();
    }

    /// "Edit plan": the plan's steps in the box, to change and send back.
    pub(super) fn edit_plan(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let rows = tasks::plan_rows(session.items(), session.subagents());
        let steps: Vec<String> = rows.iter().enumerate().map(|(ix, row)| format!("{}. {}", ix + 1, row.text)).collect();
        let text = format!("Change the plan to:\n{}", steps.join("\n"));
        self.composer.update(cx, |composer, cx| composer.set_text(text, window, cx));
    }

    /// "Open in Agents ↗" (the Code view) or "See changes ↗" (the Agents tab).
    pub(super) fn plan_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.session.clone();
        match self.host {
            Host::CodePanel => crate::pages::agents::open_task(session, window, cx),
            Host::AgentsTab => crate::pages::changes::review_task(session, None, window, cx),
        }
    }

    /// "Show" on the pinned plan: scroll the plan card into view.
    pub(super) fn show_plan(&mut self, cx: &mut Context<Self>) {
        if let Some(row) = self.rows.iter().position(|row| *row == Row::Plan) {
            self.list.scroll_to_reveal_item(row);
        }
        cx.notify();
    }

    /// Bring request `approval` into view: a plan step's request sits in
    /// the plan card; the others always show above the box.
    pub fn show_request(&mut self, approval: &str, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let held = session.subagents().iter().any(|agent| super::plan::approval_of(session.approvals(), agent).is_some_and(|request| &*request.id == approval));
        if held {
            self.show_plan(cx);
        }
    }

    /// Whether the chat is scrolled up from its end.
    fn scrolled_up(&self) -> bool {
        let top = self.list.logical_scroll_top();
        self.rows.len() > 1 && !self.list.is_scrolled_to_end().unwrap_or(true) && top.item_ix + 1 < self.rows.len()
    }

    /// "● flaky watcher test is ready to review  Review": another task
    /// finished.
    fn render_ready(&self, t: &Tokens, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.host != Host::CodePanel {
            return None;
        }
        let ready = tasks::tasks(cx)
            .into_iter()
            .find(|task| task.column == tasks::Column::ReadyToReview && task.session != self.session)?;
        let session = ready.session.clone();
        Some(
            h_flex()
                .w_full()
                .flex_none()
                .gap(px(8.))
                .py(px(7.))
                .px(px(12.))
                .bg(with_alpha(t.green, 0x0f))
                .border_b_1()
                .border_color(t.veil(0x0f))
                .child(div().flex_none().size(px(6.)).rounded_full().bg(t.green))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.))
                        .text_color(t.text_secondary)
                        .child(SharedString::from(format!("{} is ready to review", ready.title))),
                )
                .child(
                    div()
                        .id("task-ready-review")
                        .control(accesskit::Role::Button, "Review", t)
                        .flex_none()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(t.green)
                        .cursor_pointer()
                        .hover(|this| this.underline())
                        .child("Review")
                        .on_click(move |_, window, cx| crate::pages::changes::review_task(session.clone(), None, window, cx)),
                )
                .into_any_element(),
        )
    }

    /// "task/tiny · 12 files not in main yet  Review  Merge into main
    /// Discard": the task's work, all on a branch of its own, as the board's
    /// card offers it.
    fn render_branch(&self, t: &Tokens, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.agent.is_some() || self.session.read(cx).is_working() {
            return None;
        }
        let branch = tasks::branch::unmerged(&self.session, cx)?;
        let action = |id: &'static str, label: SharedString, color: Hsla, run: Box<dyn Fn(&mut Window, &mut App)>| {
            div()
                .id(id)
                .control(accesskit::Role::Button, label.clone(), t)
                .flex_none()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(color)
                .cursor_pointer()
                .hover(|this| this.underline())
                .child(label)
                .on_click(move |_, window, cx| run(window, cx))
        };
        let (review, merge, discard) = (self.session.clone(), self.session.clone(), self.session.clone());
        let files = if branch.files == 1 { "1 file".to_owned() } else { format!("{} files", branch.files) };
        Some(
            h_flex()
                .w_full()
                .flex_none()
                .gap(px(10.))
                .py(px(7.))
                .px(px(12.))
                .bg(with_alpha(t.green, 0x0f))
                .border_b_1()
                .border_color(t.veil(0x0f))
                .child(Icon::new(IconName::GitBranch).size(px(12.)).text_color(t.green))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.))
                        .text_color(t.text_secondary)
                        .child(SharedString::from(format!("{} · {files} not in {} yet", branch.branch, branch.base))),
                )
                .child(action("task-branch-review", "Review".into(), t.text_secondary, Box::new(move |window, cx| crate::pages::changes::review_task(review.clone(), None, window, cx))))
                .child(action("task-branch-merge", format!("Merge into {}", branch.base).into(), t.green, Box::new(move |window, cx| tasks::branch::merge(&merge, window, cx))))
                .child(action("task-branch-discard", "Discard".into(), t.red, Box::new(move |window, cx| tasks::branch::discard(&discard, window, cx))))
                .into_any_element(),
        )
    }

    /// Requests no plan step holds: the lead's own, a question.
    fn render_loose_requests(&self, keyboard: bool, t: &Tokens, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let session = self.session.read(cx);
        let held: Vec<Arc<str>> = session
            .subagents()
            .iter()
            .filter_map(|agent| super::plan::approval_of(session.approvals(), agent).map(|approval| approval.id.clone()))
            .collect();
        let loose: Vec<dove_agents::Approval> = session.approvals().filter(|approval| !held.contains(&approval.id)).cloned().collect();
        loose.iter().map(|approval| div().w_full().px(px(14.)).pb(px(10.)).child(self.render_request(approval, true, keyboard, t, cx)).into_any_element()).collect()
    }

    /// In an agent's own chat, its request (Allow, a question): no plan
    /// card holds it there.
    fn render_agent_requests(&self, agent: &str, keyboard: bool, t: &Tokens, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let session = self.session.read(cx);
        let request = tasks::find_agent(session.subagents(), agent).and_then(|agent| super::plan::approval_of(session.approvals(), agent)).cloned();
        request.iter().map(|approval| div().w_full().px(px(14.)).pb(px(10.)).child(self.render_request(approval, true, keyboard, t, cx)).into_any_element()).collect()
    }
}

/// Whether the plan card, `painted` where it is (`None`: the list drew only
/// rows above or below it), is out of the chat's `viewport`: above it
/// (5300, 7100) or below.
fn plan_scrolled_away(painted: Option<Bounds<Pixels>>, viewport: Bounds<Pixels>) -> bool {
    viewport.size.height > px(0.) && painted.is_none_or(|card| card.bottom() <= viewport.top() || card.top() >= viewport.bottom())
}

/// Put `files` back as they were before the agents changed them, and close
/// the tabs of the ones that go (a file they made), asking first when one
/// changed since (your own edits would go too). Then `then` gets what each
/// file held before (for Undo), and whether every one is back; Cancel on
/// the question leaves everything as it is, `then` too. With nothing to ask,
/// `then` still runs after the current update: callers call this from the
/// view `then` updates.
pub(super) fn undo_files(
    files: &[FileChanges],
    window: &mut Window,
    cx: &mut App,
    then: impl FnOnce(Vec<(PathBuf, Option<String>)>, bool, &mut Window, &mut App) + 'static,
) {
    let plan = undo_plan(files, |path| std::fs::read_to_string(path).ok());
    let warning = edited_since(&plan);
    let finish = move |window: &mut Window, cx: &mut App| {
        let restored = plan.steps.iter().map(|(path, _)| (path.clone(), std::fs::read_to_string(path).ok())).collect();
        let errors = apply_undo(&plan);
        if !errors.is_empty() {
            notify(window, cx, Level::Error, format!("Couldn't restore {}", errors.join("; ")));
        }
        crate::workspace::close_removed(plan.removed(), window, cx);
        then(restored, errors.is_empty() && plan.unrestorable.is_empty(), window, cx);
    };
    let Some(warning) = warning else { return window.defer(cx, finish) };
    let answer = Confirm::new("Put back the files the agent changed?").detail(warning).danger("Put back").cancel("Cancel").ask(window, cx);
    window
        .spawn(cx, async move |cx| {
            if let Some(0) = answer.await {
                let _ = cx.update(finish);
            }
        })
        .detach();
}

/// What putting the files back would drop: the files changed since the
/// agents' edits, by name.
fn edited_since(plan: &UndoPlan) -> Option<String> {
    if plan.edited_since.is_empty() {
        return None;
    }
    let names: Vec<String> = plan
        .edited_since
        .iter()
        .map(|path| path.file_name().map_or_else(|| path.display().to_string(), |name| name.to_string_lossy().into_owned()))
        .collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    Some(format!("{} changed since; putting the files back drops those changes too.", join_and(&names)))
}

/// Each task's unsent box while another shows (or none), by session.
#[derive(Default)]
struct Drafts(HashMap<EntityId, Draft>);

impl Global for Drafts {}

/// Message `item` back in the box: what you wrote, what was attached, and
/// the passage it replied to (its leading "> " lines) quoted above the box
/// again. `None`: it isn't a message.
pub(super) fn draft_of(item: &Item) -> Option<Draft> {
    let Item::User { text, attachments, .. } = item else { return None };
    let (passage, said) = chat::split_passage(text);
    let reply = passage.map(|passage| (SharedString::from(chat::preview(&passage, 27)), passage));
    Some(Draft { text: said.to_string(), attachments: attachments.clone(), quotes: Vec::new(), reply })
}

/// `said` as the box sends it: after the passage it replies to, if any.
fn replying(passage: Option<&str>, said: String) -> String {
    match passage {
        Some(passage) => format!("{}\n\n{said}", quote_block(passage)),
        None => said,
    }
}

/// The "Rewind" button: yellow, dark text, named for screen readers.
fn rewind_button(t: &Tokens) -> Stateful<Div> {
    div()
        .id("rewind-confirm")
        .control(accesskit::Role::Button, "Rewind", t)
        .flex_none()
        .py(px(4.))
        .px(px(11.))
        .rounded(px(6.))
        .bg(t.yellow)
        .text_size(px(12.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(t.chrome_bg)
        .cursor_pointer()
        .hover(|this| this.opacity(0.9))
        .child("Rewind")
}

/// "a, b and c".
fn join_and(parts: &[&str]) -> String {
    match parts {
        [] => String::new(),
        [one] => (*one).to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// How full the context would be once the items from `from` on are gone:
/// the share of the conversation's text before it.
pub(super) fn context_after(items: &[Item], from: usize, used: f32) -> f32 {
    let size = |item: &Item| match item {
        Item::User { text, .. } | Item::Assistant { text, .. } | Item::Thinking { text, .. } => text.len(),
        Item::Tool(call) => call.output.len() + call.title.len(),
        _ => 0,
    };
    let total: usize = items.iter().map(size).sum();
    if total == 0 {
        return used;
    }
    let kept: usize = items[..from.min(items.len())].iter().map(size).sum();
    used * kept as f32 / total as f32
}

/// The agent's own turn runs. An agent it handed work to asking for you
/// puts the session in "needs you" without starting a turn, and a lead
/// whose turn ended while its agents work holds for them: either way its
/// chat box keeps Send, and nothing in its chat is being written.
pub(super) fn turn_runs(session: &AgentSession) -> bool {
    session.is_working() && !session.is_held() && session.turn_started().is_some()
}

/// A message that never left: the last of yours, followed only by an
/// error, with the turn over.
fn unsent(session: &AgentSession) -> Option<usize> {
    // The lead's turn, not the task: a lead whose turn failed holds for the
    // agents still at work, and the task reads Working (or Needs you).
    if turn_runs(session) {
        return None;
    }
    let items = session.items();
    let last_user = items.iter().rposition(|item| matches!(item, Item::User { text, .. } if !crate::panes::agent::turns::is_injected(text)))?;
    let after = &items[last_user + 1..];
    let errored = after.iter().any(|item| matches!(item, Item::Notice { level: NoticeLevel::Error, .. }));
    let answered = after.iter().any(|item| matches!(item, Item::Assistant { text, .. } if !text.trim().is_empty()) || matches!(item, Item::Tool(_)));
    (errored && !answered).then_some(last_user)
}

/// The model's name and its provider's logo for the box ("Opus 5.5").
fn model_label(model: Option<&str>, cx: &App) -> Option<(SharedString, Option<&'static str>)> {
    let model = model?;
    let name = tasks::model_choices(cx)
        .into_iter()
        .find(|choice| &*choice.id == model)
        .map(|choice| SharedString::from(super::model_menu::short_name(&choice.name).to_string()))
        .unwrap_or_else(|| SharedString::from(pretty_model(model)));
    Some((name, crate::chrome::provider_logo::logo(model, model.split_once('/').map(|(provider, _)| provider))))
}

/// "anthropic/claude-opus-5-5" as "Opus 5.5".
pub(crate) fn pretty_model(model: &str) -> String {
    let id = model.rsplit('/').next().unwrap_or(model);
    let id = id.strip_prefix("claude-").unwrap_or(id);
    let mut words: Vec<String> = Vec::new();
    for part in id.split('-') {
        match (words.last_mut(), part.parse::<u32>()) {
            (Some(last), Ok(number)) if last.chars().last().is_some_and(|c| c.is_ascii_digit()) => {
                last.push('.');
                last.push_str(&number.to_string());
            }
            _ => {
                let mut chars = part.chars();
                words.push(chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect()));
            }
        }
    }
    words.join(" ")
}

/// Put `code` in `composer`: lines as quoted lines, a file or folder as an
/// attachment.
pub(super) fn add_code(composer: &Entity<Composer>, code: Vec<CodeRef>, window: &mut Window, cx: &mut App) {
    let root = cx.try_global::<PaneDeps>().map(|deps| deps.project.read(cx).root().to_path_buf());
    composer.update(cx, |composer, cx| {
        let mut paths = Vec::new();
        for code in code {
            match (code.lines, code.text) {
                (Some((first, last)), Some(text)) => {
                    let place = root
                        .as_deref()
                        .and_then(|root| code.path.strip_prefix(root).ok())
                        .map_or_else(|| code.path.to_string_lossy().into_owned(), |path| path.to_string_lossy().replace('\\', "/"));
                    let quote = Quote {
                        excerpt: Excerpt {
                            path: place,
                            first: first as usize,
                            last: last as usize,
                            language: crate::panes::language_for(&code.path).to_owned(),
                            code: text.trim_end_matches('\n').to_owned(),
                            marked: None,
                            labelled: true,
                        },
                        before: false,
                        source: Source::File,
                    };
                    composer.attach_lines(quote, window, cx);
                }
                _ => paths.push(code.path),
            }
        }
        if !paths.is_empty() {
            composer.attach_paths(paths, window, cx);
        }
        composer.focus(window, cx);
    });
}

/// The "+ Context" menu's rows ("Agents panel · interactions" › + Context).
/// `symbols` opens the host's symbol picker.
pub(super) fn context_items(composer: &Entity<Composer>, symbols: Rc<dyn Fn(&mut Window, &mut App)>, cx: &App) -> Vec<MenuItem> {
    let workspace = cx.try_global::<PaneDeps>().and_then(|deps| deps.workspace.upgrade());
    let open: Vec<PathBuf> = workspace.as_ref().map(|workspace| workspace.read(cx).open_file_paths(cx)).unwrap_or_default();
    let output = workspace.as_ref().and_then(|workspace| workspace.read(cx).terminal_output(cx));
    let (errors, warnings) = crate::panes::problems::counts(cx);
    let changed: Vec<PathBuf> = cx
        .try_global::<PaneDeps>()
        .and_then(|deps| {
            let project = deps.project.read(cx);
            let root = project.git_root()?.to_path_buf();
            Some(project.git()?.files.iter().map(|file| root.join(&file.path)).collect())
        })
        .unwrap_or_default();
    let (files, tabs, git, web, image) = (composer.clone(), composer.clone(), composer.clone(), composer.clone(), composer.clone());
    let (problems, terminal) = (composer.clone(), composer.clone());
    let ran = output.as_ref().map(|(source, _)| source.clone()).unwrap_or_default();
    vec![
        MenuItem::new("Files and folders…").icon(IconName::FileText).kbd("@").on_select(move |_, cx| files.update(cx, |composer, cx| composer.choose_files(cx))),
        MenuItem::new("Symbols…").icon(IconName::Braces).kbd("#").on_select(move |window, cx| symbols(window, cx)),
        MenuItem::separator(),
        MenuItem::new("Open tabs").icon(IconName::Columns2).detail(open.len().to_string()).disabled(open.is_empty()).on_select(move |window, cx| {
            let paths = open.clone();
            tabs.update(cx, |composer, cx| composer.attach_paths(paths, window, cx));
        }),
        MenuItem::new("Terminal output").icon(IconName::Terminal).detail(ran).disabled(output.is_none()).on_select(move |window, cx| {
            if let Some((source, text)) = output.clone() {
                let quote = Quote::text(&source, &text, Source::Output);
                terminal.update(cx, |composer, cx| composer.attach_lines(quote, window, cx));
            }
        }),
        MenuItem::new("Problems")
            .icon(IconName::TriangleAlert)
            .detail((errors + warnings).to_string())
            .disabled(errors + warnings == 0)
            .on_select(move |window, cx| {
                let report = problems_report(cx);
                if !report.is_empty() {
                    let quote = Quote::text("Problems", &report, Source::Problems);
                    problems.update(cx, |composer, cx| composer.attach_lines(quote, window, cx));
                }
            }),
        MenuItem::new("Git changes")
            .icon(IconName::GitBranch)
            .detail(format!("{} files", changed.len()))
            .disabled(changed.is_empty())
            .on_select(move |window, cx| {
                let paths = changed.clone();
                git.update(cx, |composer, cx| composer.attach_paths(paths, window, cx));
            }),
        MenuItem::separator(),
        MenuItem::new("A web page…").icon(IconName::Globe).on_select(move |window, cx| {
            web.update(cx, |composer, cx| {
                let text = composer.text(cx);
                composer.set_text(format!("{text}{}Read this page: https://", if text.is_empty() { "" } else { "\n" }), window, cx);
            })
        }),
        MenuItem::new("An image or screenshot…").icon(IconName::Paperclip).kbd(crate::palette::keys_in(&gpui_kit::component::input::Paste, &["Input"], cx).unwrap_or_default()).on_select(move |_, cx| image.update(cx, |composer, cx| composer.choose_files(cx))),
    ]
}

/// The problems the editor reports, one a line as a compiler prints them
/// ("crates/x/src/a.rs:12:5: error: …"), errors first.
fn problems_report(cx: &mut App) -> String {
    let root = cx.try_global::<PaneDeps>().map(|deps| deps.project.read(cx).root().to_path_buf());
    let store = crate::panes::problems::store(cx);
    let store = store.read(cx);
    let mut lines: Vec<(bool, String)> = Vec::new();
    for file in store.files() {
        let path = file.path.as_deref().map(|path| {
            let shown = root.as_deref().and_then(|root| path.strip_prefix(root).ok()).unwrap_or(path);
            shown.to_string_lossy().replace('\\', "/")
        });
        for problem in &file.problems {
            let diagnostic = &problem.diagnostic;
            let severity = match diagnostic.severity {
                dove_build::Severity::Error => "error",
                dove_build::Severity::Warning => "warning",
                dove_build::Severity::Note => "note",
                dove_build::Severity::Help => "help",
            };
            let place = match (&path, diagnostic.line, diagnostic.col) {
                (None, ..) => String::new(),
                (Some(path), 0, _) => format!("{path}: "),
                (Some(path), line, 0) => format!("{path}:{line}: "),
                (Some(path), line, col) => format!("{path}:{line}:{col}: "),
            };
            lines.push((severity == "error", format!("{place}{severity}: {}", problem.message.replace('\n', " "))));
        }
    }
    lines.sort_by_key(|(error, _)| !error);
    lines.into_iter().map(|(_, line)| line).collect::<Vec<_>>().join("\n")
}

impl Render for TaskView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = tokens(cx);
        let this = cx.entity();
        let chat = list(self.list.clone(), move |ix, window, cx| this.update(cx, |this, cx| this.render_row(ix, window, cx)))
            .size_full()
            .into_any_element();
        // The plan card reports where it is painted; after the list, `watch`
        // checks that against the chat's view and draws again when the
        // card went out of view or came back (a card scrolled far away is
        // not painted at all, so nothing else would).
        let has_plan = self.agent.is_none() && self.rows.contains(&Row::Plan);
        let pinned = (has_plan && self.plan_away.get()).then(|| self.render_pinned_plan(&t, cx));
        self.plan_bounds.set(None);
        let watch = {
            let (slot, away, reveal, list, view) =
                (self.plan_bounds.clone(), self.plan_away.clone(), self.reveal_row.clone(), self.list.clone(), cx.weak_entity());
            canvas(
                move |_, window, _| {
                    let now = has_plan && plan_scrolled_away(slot.get(), list.viewport_bounds());
                    let mut redraw = now != away.replace(now);
                    if let Some(row) = reveal.take()
                        && let Some(bounds) = list.bounds_for_item(row)
                    {
                        let below = bounds.bottom() - list.viewport_bounds().bottom();
                        if below > px(0.) {
                            list.scroll_by(below);
                            redraw = true;
                        }
                    }
                    if redraw {
                        window.on_next_frame(move |_, cx| {
                            view.update(cx, |_, cx| cx.notify()).ok();
                        });
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full()
        };
        let ready = self.render_ready(&t, cx);
        // Held by Settings › Agents › Tasks at once: nothing has read its
        // prompt yet, so the chat shows it and why it waits.
        let held = if self.agent.is_none() { crate::ai::queue::held(&self.session, cx).map(|held| held_card(held, &self.session, &t)) } else { None };
        let branch = self.render_branch(&t, cx);
        let keyboard = window.last_input_was_keyboard();
        let loose = match self.agent.clone() {
            None => self.render_loose_requests(keyboard, &t, cx),
            Some(agent) => self.render_agent_requests(&agent, keyboard, &t, cx),
        };
        // Not while a rewind waits on you: its card is what to look at.
        let latest = (self.scrolled_up() && self.rewind.is_none()).then(|| {
            let list = self.list.clone();
            div().absolute().bottom(px(8.)).left_0().right_0().flex().justify_center().child(
                h_flex()
                    .id("chat-latest")
                    .control(accesskit::Role::Button, "Jump to the latest", &t)
                    .gap(px(5.))
                    .py(px(4.))
                    .px(px(10.))
                    .rounded(px(13.))
                    .bg(t.tooltip_bg)
                    .border_1()
                    .border_color(t.veil(0x1a))
                    .shadow(vec![Tokens::drop_shadow(&t, 4., 12., 0x60)])
                    .cursor_pointer()
                    .child(Icon::new(IconName::ArrowDown).size(px(13.)).text_color(t.text))
                    .child(div().text_size(px(12.)).text_color(t.text).child("Latest"))
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        list.scroll_to(ListOffset { item_ix: usize::MAX / 2, offset_in_item: px(0.) });
                        cx.notify();
                    })),
            )
        });
        let card = self.context_card.then(|| {
            let session = self.session.read(cx);
            let anchor = self.composer.read(cx).ring_anchor();
            ContextCard::new(session.usage().clone(), session.items(), anchor).render(&t, cx.listener(|this, _: &MouseDownEvent, _, cx| {
                this.context_card = false;
                cx.notify();
            }))
        });
        // A flow task: its flow, its steps and what the flow asks you (flow_runs).
        let flow = if self.agent.is_none() { crate::flow_runs::task::section(&self.session, window, cx) } else { None };
        // A task on no flow of its own that paused (sheet 151912's cards).
        let paused = if self.agent.is_none() && flow.is_none() { crate::flow_runs::task::loose(&self.session, window, cx) } else { None };
        // Its steps say what each agent does: no plan card under them.
        let pinned = pinned.filter(|_| flow.is_none());
        // Its turn runs: Enter queues, Ctrl+Enter steers (the hint under the box).
        let busy = self.agent.is_none() && turn_runs(self.session.read(cx));
        // An agent's chat says "Steer Worker…" while it works.
        let placeholder = self.placeholder(cx);
        if placeholder != self.placeholder {
            self.placeholder = placeholder.clone();
            self.composer.update(cx, |composer, cx| composer.set_placeholder(placeholder, window, cx));
        }
        v_flex()
            .id("task-view")
            .relative()
            .track_focus(&self.focus_handle)
            // Esc closes the context card over the box before the box
            // takes it as Stop.
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() && this.context_card {
                    this.context_card = false;
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .size_full()
            // Files dropped anywhere on the chat attach to its box. Its
            // popovers occlude, so a drop on them is refused on purpose.
            .group(DROP_GROUP)
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.composer.update(cx, |composer, cx| {
                    composer.add_paths(paths.paths().to_vec(), cx);
                    composer.focus(window, cx);
                });
            }))
            .children(flow)
            .children(paused)
            .children(pinned)
            .children(ready)
            .children(held)
            .children(branch)
            .child(div().relative().flex_1().min_h_0().w_full().child(chat).child(watch).child(chat_scrollbar(&self.list, &t)).children(latest))
            .children(loose)
            .children(if self.agent.is_none() { super::queued::queued_rows(&self.session, &self.composer, &t, cx) } else { None })
            .child(div().flex_none().w_full().px(px(10.)).pb(px(10.)).child(self.composer.clone()))
            .children(busy.then(|| super::queued::hint(&t)))
            .children(self.menu.as_ref().map(|(menu, _)| menu_overlay(menu, cx)))
            .children(self.symbol_picker.as_ref().map(|(picker, _)| deferred(picker.clone()).with_priority(2)))
            .children(card)
            .child(drop_target(&t))
    }
}

/// A task Tasks at once holds: the prompt it starts with, as your bubble,
/// and why it waits ("5 tasks at once; 5 are working"). Kept from before
/// dove closed, it waits for you: Start sends its prompt as soon as a slot
/// is free.
pub(crate) fn held_card(held: crate::ai::queue::Held, session: &Entity<AgentSession>, t: &Tokens) -> AnyElement {
    let (head, foot) = if held.parked { ("Waiting for you to start it", "Start sends its prompt once a slot is free.") } else { ("Waiting for a free slot", "It starts when one of them finishes.") };
    let note = v_flex()
        .min_w_0()
        .gap(px(2.))
        .child(div().text_size(px(12.5)).text_color(t.text).child(head))
        .child(div().text_size(px(12.)).text_color(t.text_muted).child(format!("{}. {foot}", held.reason)));
    let start = held.parked.then(|| {
        let session = session.clone();
        Btn::new("held-task-start", "Start").small().primary().on_click(move |_, _, cx| crate::ai::queue::start_now(&session, cx))
    });
    v_flex()
        .id("held-task")
        .flex_none()
        .w_full()
        .px(px(14.))
        .pt(px(12.))
        .gap(px(10.))
        .child(super::chat::said_bubble(held.prompt.into(), t))
        .child(
            h_flex()
                .w_full()
                .items_start()
                .gap(px(7.))
                .child(Icon::new(IconName::Clock).flex_none().mt(px(2.)).size(px(13.)).text_color(t.text_muted))
                .child(note)
                .children(start.map(|start| div().flex_none().ml_auto().child(start))),
        )
        .into_any_element()
}

/// What Stop asks before it stops a task with `working` agents at work, or
/// one Esc asked to stop (`ask`): the question and the line under it.
/// `None`: nothing to ask, it stops (Stop clicked on a task working alone).
fn stop_question(working: usize, ask: bool) -> Option<(String, &'static str)> {
    const TEAM: &str = "They stop where they are. What they changed is kept, and Resume goes on from there.";
    match working {
        0 if ask => Some(("Stop this task?".into(), "It stops where it is. What it changed is kept, and Resume goes on from there.")),
        0 => None,
        1 => Some(("Stop this task and its agent?".into(), TEAM)),
        count => Some((format!("Stop this task and its {count} agents?"), TEAM)),
    }
}

/// Ask `question` (Stop / Keep working; Enter stops, Esc keeps it working),
/// then `stop`; without a question, `stop` at once.
fn confirm_stop(question: Option<(String, &'static str)>, window: &mut Window, cx: &mut App, stop: impl FnOnce(&mut App) + 'static) {
    let Some((title, detail)) = question else { return stop(cx) };
    let answer = Confirm::new(title).detail(detail).danger("Stop").cancel("Keep working").default_choice(0).ask(window, cx);
    window
        .spawn(cx, async move |cx| {
            if let Some(0) = answer.await {
                let _ = cx.update(|_, cx| stop(cx));
            }
        })
        .detach();
}

/// The group the chat's drop highlight follows.
const DROP_GROUP: &str = "task-drop";

/// The chat's one drop highlight: hidden until files are dragged over the
/// chat, then a blue outline over all of it saying a drop attaches them.
/// It has no handlers, so it never takes the pointer from what is under it.
fn drop_target(t: &Tokens) -> Div {
    let (border, tint) = (t.blue, with_alpha(t.blue, 0x14));
    div().absolute().inset_0().p(px(6.)).child(
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(10.))
            .border_2()
            .text_size(px(13.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(t.blue)
            .invisible()
            .group_drag_over::<ExternalPaths>(DROP_GROUP, move |style| style.visible().bg(tint).border_color(border))
            .child("Drop to attach"),
    )
}

/// The chat's scrollbar: a thin thumb on the right edge, as the editor's,
/// over the list (no track, so the chat keeps its full width).
fn chat_scrollbar(list: &ListState, t: &Tokens) -> impl IntoElement {
    let (thumb, hover, active) = (t.veil(0x14), t.veil(0x24), t.veil(0x33));
    let thumb_style = |bg: Hsla| move |style: ScrollbarThumbStyle| style.bg(bg).width(px(6.)).inset(px(0.)).radius(px(3.));
    div().absolute().top_0().left_0().size_full().child(
        Scrollbar::vertical(list).mode(ScrollbarMode::Always).styles(|styles| {
            styles
                .track(|style| style.width(px(8.)))
                .track_hover(|style| style.width(px(8.)))
                .track_active(|style| style.width(px(8.)))
                .thumb(thumb_style(thumb))
                .thumb_hover(thumb_style(hover))
                .thumb_active(thumb_style(active))
        }),
    )
}

#[cfg(test)]
mod tests {
    use core::prelude::v1::test;
    use dove_agents::{Attachment, Item};
    use gpui_kit::*;

    use super::{context_after, draft_of, edited_since, join_and, pretty_model, replying, stop_question, undo_files};
    use crate::changes::edits::FileChanges;

    #[test]
    fn stopping_a_team_at_work_or_by_escape_asks_first() {
        let title = |working, ask| stop_question(working, ask).map(|(title, _)| title);
        // Stop clicked on a task working alone stops at once.
        assert_eq!(title(0, false), None);
        // Esc never stops work without asking, a task working alone too.
        assert_eq!(title(0, true).as_deref(), Some("Stop this task?"));
        assert_eq!(title(1, false).as_deref(), Some("Stop this task and its agent?"));
        assert_eq!(title(2, true).as_deref(), Some("Stop this task and its 2 agents?"));
    }

    #[test]
    fn models_read_by_their_names() {
        assert_eq!(pretty_model("anthropic/claude-opus-5-5"), "Opus 5.5");
        assert_eq!(pretty_model("fake/scripted"), "Scripted");
    }

    #[test]
    fn a_rewind_says_what_goes() {
        assert_eq!(join_and(&["1 reply", "the plan", "the work of Worker"]), "1 reply, the plan and the work of Worker");
        assert_eq!(join_and(&["Worker"]), "Worker");
    }

    #[test]
    fn the_context_after_a_rewind_is_the_share_kept() {
        let text = |n: usize| Item::Assistant { id: format!("a{n}").into(), text: "x".repeat(n) };
        let items = [text(25), text(75)];
        assert!((context_after(&items, 1, 0.4) - 0.1).abs() < 1e-6);
        assert_eq!(context_after(&[], 0, 0.3), 0.3);
    }

    #[test]
    fn putting_files_back_asks_when_one_changed_since() {
        let mut plan = crate::changes::edits::UndoPlan::default();
        assert_eq!(edited_since(&plan), None, "nothing of yours would go");
        plan.edited_since = vec!["/repo/src/foo.rs".into(), "/repo/bar.rs".into()];
        assert_eq!(edited_since(&plan).as_deref(), Some("foo.rs and bar.rs changed since; putting the files back drops those changes too."));
    }

    #[test]
    fn a_message_comes_back_with_its_attachments_and_the_passage_it_replied_to() {
        let screenshot = Attachment::from_path(std::path::Path::new("/tmp/shot.png"));
        let text = replying(Some("I split it into 4 steps\n\nand ran them"), "why 4?".into());
        assert_eq!(text, "> I split it into 4 steps\n>\n> and ran them\n\nwhy 4?");
        let message = Item::User { id: "u".into(), text: text.clone(), attachments: vec![screenshot.clone()] };
        let draft = draft_of(&message).unwrap();
        assert_eq!(draft.text, "why 4?");
        assert_eq!(draft.attachments, vec![screenshot]);
        assert_eq!(draft.reply, Some(("I split it into 4 steps".into(), "I split it into 4 steps\n\nand ran them".to_string())));
        // Sent again, it is the message it was.
        assert_eq!(replying(draft.reply.as_ref().map(|(_, passage)| passage.as_str()), draft.text), text);
        // Without a passage it is what you wrote.
        let plain = draft_of(&Item::User { id: "p".into(), text: "fix this layout".into(), attachments: Vec::new() }).unwrap();
        assert_eq!((plain.text.as_str(), plain.reply), ("fix this layout", None));
        assert_eq!(draft_of(&Item::Assistant { id: "a".into(), text: "done".into() }), None);
    }

    /// Rewind and Retry put back files nobody touched since the agent from
    /// inside the chat's own update, then update the chat (#314): that
    /// happens once the click is over, never inside it.
    #[test]
    fn putting_back_untouched_files_finishes_after_the_click() {
        let dir = std::env::temp_dir().join(format!("dove-undo-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let made = dir.join("CHANGELOG.md");
        std::fs::write(&made, "# Changes\n").unwrap();
        let files = vec![FileChanges { path: made.clone(), before: None, restorable: true, after: Some("# Changes\n".into()), added: 1, removed: 0, agents: Vec::new() }];
        let cx = gpui_test::TestAppContext::single();
        let window = cx.update(|cx| cx.open_window(WindowOptions::default(), |_, cx| cx.new(|_| EmptyView)).expect("the test platform opens windows"));
        let chat = cx.update(|cx| cx.new(|_| (0, false)));
        cx.update(|cx| {
            window
                .update(cx, |_, window, cx| {
                    let view = chat.downgrade();
                    chat.update(cx, |_, cx| {
                        undo_files(&files, window, cx, move |_, all, _, cx| {
                            view.update(cx, |chat, _| *chat = (chat.0 + 1, all)).unwrap();
                        });
                    });
                })
                .unwrap();
        });
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| *chat.read(cx)), (1, true), "the chat heard once that every file is back");
        assert!(!made.exists(), "the file the agent made is gone");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
