//! The agents manager (design/dove-agents-manager-ivory.png,
//! design/code/frame-agents-manager-ivory.html): a sheet over a scrim with
//! every session as a tree (each Flock session with its subagents nested
//! under it), filtered by status in the sidebar, and the selected agent's
//! task, model, activity, usage and lineage on the right. Kill ends a
//! session; Open transcript focuses its block; double-clicking a row opens
//! that agent's own chat in the agents panel (a session's: its task's); the
//! sidebar's New agent starts a session. A
//! session dove's closing interrupted (or one of its agents) shows a card
//! with Resume, which takes the session and every agent under it up again.
//!
//! The sheet is an overlay: render the entity over the workspace at all
//! times. It draws nothing while hidden and animates its own entrance and
//! exit, so callers only call [`AgentsManager::show`] and
//! [`AgentsManager::hide`], and act on [`AgentsManagerEvent`]s.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use dove_agents::{ApprovalKind, Item, Status};
use gpui_kit::assets::IconName;
use gpui_kit::component::{Icon, h_flex, scroll::ScrollableElement as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::{
    agents::{AgentSession, AgentStore, AgentStoreEvent, status_color},
    chrome::{
        agent_stack::{
            ButtonKind, activity_label, activity_line, agent_button, agent_logo, context_bar, format_cost,
            format_elapsed, format_tokens, session_color, status_pill, total_tokens, worker_logo,
        },
        flight_bar::key_chip,
        workers,
    },
    motion,
    theme::{Tokens, tokens},
};

#[derive(Clone)]
pub enum AgentsManagerEvent {
    /// Focus this session's agent block (opening it if needed). Sent for
    /// Open transcript; the manager hides itself.
    OpenSession(Entity<AgentSession>),
    /// Open this session's task in the agents panel on the agent's own
    /// chat (a subagent by name; `None`: the task's), for a row
    /// double-clicked; the manager hides itself.
    OpenAgent(Entity<AgentSession>, Option<Arc<str>>),
    /// New agent: what the New agent binding (Ctrl+Shift+A) does; the
    /// manager hides itself.
    NewAgent,
    /// Esc, Close or a click on the scrim.
    Dismissed,
}

/// The sidebar's status filters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Filter {
    All,
    Running,
    Waiting,
    NeedsYou,
    Done,
    Ended,
}

impl Filter {
    const ALL: [Filter; 6] = [
        Filter::All,
        Filter::Running,
        Filter::Waiting,
        Filter::NeedsYou,
        Filter::Done,
        Filter::Ended,
    ];

    fn label(self) -> &'static str {
        match self {
            Filter::All => "All",
            Filter::Running => "Running",
            Filter::Waiting => "Waiting",
            Filter::NeedsYou => "Needs you",
            Filter::Done => "Done",
            Filter::Ended => "Ended",
        }
    }

    /// Whether an agent in `status` (waiting on the user when `needs_you`)
    /// passes. An interrupted one waits on the user too: for Resume. A task
    /// `held` by Settings › Agents › Tasks at once has not started: it only
    /// waits for a free slot, whatever its status says.
    fn matches(self, status: &Status, needs_you: bool, held: bool) -> bool {
        match self {
            Filter::All => true,
            Filter::Waiting => held,
            _ if held => false,
            Filter::Running => !needs_you && matches!(status, Status::Working | Status::Starting),
            Filter::NeedsYou => needs_you || matches!(status, Status::NeedsYou | Status::Interrupted),
            Filter::Done => matches!(status, Status::Done | Status::Idle),
            Filter::Ended => is_ended(status),
        }
    }

    fn color(self, t: &Tokens) -> Hsla {
        match self {
            Filter::All => t.line_number,
            Filter::Running => t.accent,
            Filter::Waiting => t.text_secondary,
            Filter::NeedsYou => t.warning,
            Filter::Done => t.status_done,
            Filter::Ended => t.text_muted,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Visibility {
    Hidden,
    Open,
    /// Fading out; becomes `Hidden` when the fade ends.
    Closing,
}

/// A row of the tree: a session, or one of its subagents (by index).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Selection {
    Session(EntityId),
    Subagent(EntityId, usize),
}

/// One line of the tree, in drawing order.
struct Entry {
    key: Selection,
    session: Entity<AgentSession>,
    /// 0 for a session; under it (with the tree connector) its workers at
    /// their depth below it.
    depth: usize,
}

// Sizes from the design that no token covers.
const SHEET_MARGIN: f32 = 24.;
const SHEET_WIDTH: f32 = 1220.;
const SHEET_HEIGHT: f32 = 800.;
const HEADER_HEIGHT: f32 = 60.;
const FOOTER_HEIGHT: f32 = 60.;
const SIDEBAR_WIDTH: f32 = 200.;
const DETAIL_WIDTH: f32 = 380.;
const NAV_HEIGHT: f32 = 32.;
/// The sidebar's New agent row.
const NEW_AGENT_HEIGHT: f32 = 30.;
const TITLE_SIZE: f32 = 17.;
const DETAIL_TITLE_SIZE: f32 = 19.;
const ROW_HEIGHT: f32 = 38.;
const ROW_LOGO: f32 = 24.;
const ROW_DOT: f32 = 9.;
/// Left padding of a nested row, and the connector's width.
const NESTED_PAD: f32 = 32.;
/// How much further in each deeper level of workers sits.
const NEST_STEP: f32 = 20.;
const CONNECTOR: f32 = 10.;
const COST_COLUMN: f32 = 70.;
const TIME_COLUMN: f32 = 64.;
const TOKENS_COLUMN: f32 = 56.;
const CONTEXT_COLUMN: f32 = 60.;
const CONTEXT_BAR: f32 = 44.;
const DETAIL_LABEL: f32 = 86.;
const DETAIL_BAR: f32 = 220.;
const HEADER_LOGO: f32 = 22.;
const HEADER_STEP: f32 = 15.4;
const MAX_HEADER_LOGOS: usize = 3;
/// Ended sessions are drawn faded, as the design draws a parked one.
const ENDED_OPACITY: f32 = 0.6;
const LINE_HEIGHT: f32 = 1.21;
/// The task line is the session's first prompt, cut here.
const MAX_TASK: usize = 400;

const FADE_IN: Duration = Duration::from_millis(180);
const FADE_OUT: Duration = Duration::from_millis(140);
const ROW_IN: Duration = Duration::from_millis(200);
const RISE_FROM: f32 = 24.;
const ROW_LIFT: f32 = 4.;
/// Elapsed times tick once a second while the sheet is open.
const TICK: Duration = Duration::from_secs(1);

/// One tree row, read out of the store before any listener is built.
struct TreeRow {
    key: Selection,
    session: Entity<AgentSession>,
    depth: usize,
    logo: AnyElement,
    name: SharedString,
    /// The project a task works on (in its folder or a task worktree).
    project: Option<SharedString>,
    color: Hsla,
    ended: bool,
    cost: Option<f64>,
    elapsed: Option<SharedString>,
    tokens: SharedString,
    context: Option<f32>,
}

type ApprovalView = (Arc<str>, SharedString, Option<SharedString>, Vec<(Arc<str>, SharedString, ApprovalKind)>);

struct Detail {
    logo: AnyElement,
    name: SharedString,
    label: &'static str,
    color: Hsla,
    task: Option<SharedString>,
    /// The project the task works on.
    project: Option<SharedString>,
    /// The agent's logo and the model it runs.
    model: Option<(AnyElement, SharedString)>,
    now: Option<SharedString>,
    usage: SharedString,
    /// The parent's logo and name, for a subagent.
    lineage: Option<(AnyElement, SharedString)>,
    failure: Option<SharedString>,
    /// dove's closing cut it off: its session (the one Resume acts on, for
    /// a subagent too), what happened and what Resume does.
    interrupted: Option<(Entity<AgentSession>, SharedString, SharedString)>,
    /// The open question and its answers, on the session that asks.
    approval: Option<(Entity<AgentSession>, ApprovalView)>,
    context: Option<f32>,
}

pub struct AgentsManager {
    visibility: Visibility,
    /// Bumped on every show and hide so entrance and exit animations replay.
    generation: u64,
    /// Bumped when the list changes filter or grouping, so rows stagger in
    /// again.
    content_generation: u64,
    focus_handle: FocusHandle,
    restore_focus: Option<FocusHandle>,
    /// Set by `hide` so the next render can hand focus back.
    restore_pending: bool,
    close_task: Option<Task<()>>,
    tick_task: Option<Task<()>>,

    store: Entity<AgentStore>,
    filter: Filter,
    /// Subagents nested under their sessions ("By parent"), or every agent
    /// as its own row.
    by_parent: bool,
    selected: Option<Selection>,
    observed: HashMap<EntityId, Subscription>,
    _store_subscription: Subscription,
}

impl EventEmitter<AgentsManagerEvent> for AgentsManager {}

impl Focusable for AgentsManager {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl AgentsManager {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let store = AgentStore::global(cx);
        let store_subscription = cx.subscribe(&store, |this, _, event: &AgentStoreEvent, cx| {
            if this.visibility == Visibility::Hidden {
                return;
            }
            if matches!(event, AgentStoreEvent::Changed) {
                this.observe_sessions(cx);
            }
            cx.notify();
        });
        Self {
            visibility: Visibility::Hidden,
            generation: 0,
            content_generation: 0,
            focus_handle: cx.focus_handle(),
            restore_focus: None,
            restore_pending: false,
            close_task: None,
            tick_task: None,
            store,
            filter: Filter::All,
            by_parent: true,
            selected: None,
            observed: HashMap::new(),
            _store_subscription: store_subscription,
        }
    }

    /// Open the sheet, or focus it when it is open.
    pub fn show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.visibility != Visibility::Open {
            if self.visibility == Visibility::Hidden {
                self.restore_focus = window.focused(cx);
            }
            self.visibility = Visibility::Open;
            self.generation += 1;
            self.content_generation += 1;
            self.restore_pending = false;
            self.close_task = None;
            self.observe_sessions(cx);
            self.tick_task = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(TICK).await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }));
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// Fade the sheet out. Focus returns to what had it before [`Self::show`]
    /// unless something else took it meanwhile.
    pub fn hide(&mut self, cx: &mut Context<Self>) {
        if self.visibility != Visibility::Open {
            return;
        }
        self.visibility = Visibility::Closing;
        self.generation += 1;
        self.restore_pending = true;
        self.tick_task = None;
        self.observed.clear();
        let fade = motion::duration(FADE_OUT, cx);
        self.close_task = Some(cx.spawn(async move |this, cx| {
            if !fade.is_zero() {
                cx.background_executor().timer(fade).await;
            }
            let _ = this.update(cx, |this, cx| {
                if this.visibility == Visibility::Closing {
                    this.visibility = Visibility::Hidden;
                    this.close_task = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    /// Whether the sheet is open (not hidden, and not fading out).
    pub fn is_visible(&self) -> bool {
        self.visibility == Visibility::Open
    }

    fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.hide(cx);
        cx.emit(AgentsManagerEvent::Dismissed);
    }

    fn observe_sessions(&mut self, cx: &mut Context<Self>) {
        let sessions: Vec<Entity<AgentSession>> = self.store.read(cx).sessions().to_vec();
        self.observed
            .retain(|id, _| sessions.iter().any(|session| session.entity_id() == *id));
        for session in sessions {
            self.observed
                .entry(session.entity_id())
                .or_insert_with(|| cx.observe(&session, |_, _, cx| cx.notify()));
        }
    }

    fn set_filter(&mut self, filter: Filter, cx: &mut Context<Self>) {
        if self.filter != filter {
            self.filter = filter;
            self.content_generation += 1;
            cx.notify();
        }
    }

    fn toggle_by_parent(&mut self, cx: &mut Context<Self>) {
        self.by_parent = !self.by_parent;
        self.content_generation += 1;
        cx.notify();
    }

    /// The tree's lines in drawing order: each session passing the filters,
    /// then (by parent) its subagents that pass. A session whose subagents
    /// pass is listed for them even when it doesn't.
    fn entries(&self, cx: &App) -> Vec<Entry> {
        let mut entries = Vec::new();
        for session in self.store.read(cx).sessions() {
            let data = session.read(cx);
            let own = self.filter.matches(data.status(), data.needs_you(), held(session, cx));
            let subagents = data.subagents();
            let passes = |ix: usize| self.filter.matches(&subagents[ix].status, false, false);
            let id = session.entity_id();
            if self.by_parent {
                // Each worker under the agent that started it, running ones
                // first, as the agents popover lists them.
                let children: Vec<(usize, usize)> = workers::workers(subagents, data.messages(), false)
                    .rows
                    .into_iter()
                    .filter(|row| passes(row.ix))
                    .map(|row| (row.ix, row.depth))
                    .collect();
                if !own && children.is_empty() {
                    continue;
                }
                entries.push(Entry {
                    key: Selection::Session(id),
                    session: session.clone(),
                    depth: 0,
                });
                entries.extend(children.into_iter().map(|(ix, depth)| Entry {
                    key: Selection::Subagent(id, ix),
                    session: session.clone(),
                    depth,
                }));
            } else {
                if own {
                    entries.push(Entry {
                        key: Selection::Session(id),
                        session: session.clone(),
                        depth: 0,
                    });
                }
                entries.extend((0..subagents.len()).filter(|ix| passes(*ix)).map(|ix| Entry {
                    key: Selection::Subagent(id, ix),
                    session: session.clone(),
                    depth: 0,
                }));
            }
        }
        entries
    }

    /// The selected line, falling back to the first one listed.
    fn current(&self, entries: &[Entry]) -> Option<(Selection, Entity<AgentSession>)> {
        self.selected
            .and_then(|key| entries.iter().find(|entry| entry.key == key))
            .or_else(|| entries.first())
            .map(|entry| (entry.key, entry.session.clone()))
    }

    /// New agent: the workspace starts a session and opens its block.
    fn new_agent(&mut self, cx: &mut Context<Self>) {
        self.hide(cx);
        cx.emit(AgentsManagerEvent::NewAgent);
    }

    /// End the selected session (not a subagent: those belong to theirs).
    fn kill(&mut self, cx: &mut Context<Self>) {
        let entries = self.entries(cx);
        if let Some((Selection::Session(_), session)) = self.current(&entries) {
            self.store.update(cx, |store, cx| store.close(&session, cx));
        }
    }

    fn open(&mut self, cx: &mut Context<Self>) {
        let entries = self.entries(cx);
        if let Some((_, session)) = self.current(&entries) {
            self.hide(cx);
            cx.emit(AgentsManagerEvent::OpenSession(session));
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.visibility != Visibility::Open || event.keystroke.modifiers.modified() {
            return;
        }
        match event.keystroke.key.as_str() {
            "escape" => self.dismiss(cx),
            "enter" => self.open(cx),
            "up" | "down" => {
                let down = event.keystroke.key == "down";
                self.move_selection(down, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    /// Select the next or previous row of the tree.
    fn move_selection(&mut self, down: bool, cx: &mut Context<Self>) {
        let entries = self.entries(cx);
        if entries.is_empty() {
            return;
        }
        let current = self.current(&entries).map(|(key, _)| key);
        let next = match current.and_then(|key| entries.iter().position(|entry| entry.key == key)) {
            None => 0,
            Some(ix) if down => (ix + 1).min(entries.len() - 1),
            Some(ix) => ix.saturating_sub(1),
        };
        self.selected = Some(entries[next].key);
        cx.notify();
    }

    /// `element` fading and lifting in as the `index`th row of the list.
    fn enter(&self, element: impl IntoElement, index: &mut usize, cx: &App) -> AnyElement {
        let delay = motion::stagger(*index, cx);
        let total = (delay + motion::duration(ROW_IN, cx)).max(Duration::from_millis(1));
        let id = ElementId::NamedInteger("agents-manager-enter".into(), (self.content_generation << 16) | *index as u64);
        *index += 1;
        div()
            .relative()
            .flex_none()
            .w_full()
            .child(element)
            .with_animation(id, Animation::new(total), move |wrapper, t| {
                let t = motion::delayed(t, delay, total);
                let eased = 1. - (1. - t).powi(5);
                wrapper.opacity(eased).top(px(ROW_LIFT * (1. - eased)))
            })
            .into_any_element()
    }

    // Drawing.

    /// Agents · $cost · time · tok ........ [logos +N] Esc
    fn render_header(&self, now: Instant, t: &Tokens, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (summary, logos, more) = {
            let store = self.store.read(cx);
            let sessions = store.sessions();
            let mut tokens_used = 0;
            let mut elapsed = Duration::ZERO;
            for entity in sessions {
                let session = entity.read(cx);
                tokens_used += total_tokens(session.usage());
                // Workers report their own usage.
                for worker in session.subagents() {
                    tokens_used += total_tokens(&worker.usage);
                }
                // A task waiting for a free slot has not started: no time yet.
                if !held(entity, cx) {
                    elapsed += now.saturating_duration_since(session.started_at());
                }
            }
            let summary = format!(
                "{} · {} · {} tok",
                format_cost(store.total_cost(cx)),
                format_total(elapsed),
                format_tokens(tokens_used)
            );
            let logos: Vec<AnyElement> = sessions
                .iter()
                .take(MAX_HEADER_LOGOS)
                .map(|session| agent_logo(session.read(cx).info(), px(HEADER_LOGO - 4.), t))
                .collect();
            (summary, logos, sessions.len().saturating_sub(MAX_HEADER_LOGOS))
        };
        // The design rings each logo in the sheet's colour, opaque.
        let ring = Hsla { a: 1., ..t.sheet_bg };
        let slots = logos.len() + usize::from(more > 0);
        let stack_width = if slots == 0 {
            0.
        } else {
            (slots - 1) as f32 * HEADER_STEP + HEADER_LOGO
        };
        let mut stack = div().relative().flex_none().h(px(HEADER_LOGO)).w(px(stack_width));
        // Back to front, so the first logo is on top.
        if more > 0 {
            stack = stack.child(
                div()
                    .absolute()
                    .top_0()
                    .left(px(HEADER_STEP * logos.len() as f32))
                    .size(px(HEADER_LOGO))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .bg(t.raised_bg)
                    .border_2()
                    .border_color(ring)
                    .text_size(px(9.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_secondary)
                    .child(SharedString::from(format!("+{more}"))),
            );
        }
        for (slot, logo) in logos.into_iter().enumerate().rev() {
            stack = stack.child(
                div()
                    .absolute()
                    .top_0()
                    .left(px(HEADER_STEP * slot as f32))
                    .size(px(HEADER_LOGO))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .bg(ring)
                    .child(logo),
            );
        }
        let hover = t.hover_bg;
        h_flex()
            .flex_none()
            .h(px(HEADER_HEIGHT))
            .px(px(20.))
            .gap(px(14.))
            .border_b_1()
            .border_color(t.border)
            .child(
                div()
                    .flex_none()
                    .text_size(px(TITLE_SIZE))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text)
                    .child("Agents"),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(t.mono_font.clone())
                    .text_size(t.row_size)
                    .text_color(t.text_secondary)
                    .child(SharedString::from(summary)),
            )
            .child(stack)
            .child(
                key_chip("Esc", t)
                    .id("agents-manager-esc")
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.dismiss(cx))),
            )
    }

    fn render_sidebar(&self, counts: [usize; Filter::ALL.len()], t: &Tokens, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mut sidebar = v_flex()
            .id("agents-manager-sidebar")
            .flex_none()
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .p(px(10.))
            .gap(px(1.))
            .bg(t.raised_bg.opacity(0.4))
            .border_r_1()
            .border_color(t.border);

        for (filter, count) in Filter::ALL.into_iter().zip(counts) {
            sidebar = sidebar.child(
                nav_item(
                    ("agents-manager-filter", filter as usize),
                    div().flex_none().size(px(8.)).rounded_full().bg(filter.color(t)),
                    filter.label(),
                    count,
                    self.filter == filter,
                    t,
                )
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.set_filter(filter, cx))),
            );
        }

        let hover = t.hover_bg;
        sidebar.child(div().flex_none().h(px(14.))).child(
            h_flex()
                .id("agents-manager-new")
                .flex_none()
                .h(px(NEW_AGENT_HEIGHT))
                .px(px(10.))
                .gap(px(8.))
                .rounded(px(8.))
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .child(
                    h_flex()
                        .flex_none()
                        .size(px(18.))
                        .justify_center()
                        .child(Icon::new(IconName::Plus).size(px(14.)).text_color(t.text_secondary)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(t.row_size)
                        .text_color(t.text)
                        .child("New agent"),
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.new_agent(cx))),
        )
    }

    /// "By parent", on the right above the tree.
    fn render_bar(&self, t: &Tokens, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let by_parent = self.by_parent;
        let hover = t.hover_bg;
        h_flex()
            .flex_none()
            .w_full()
            .px(px(2.))
            .pb(px(8.))
            .justify_end()
            .child(
                h_flex()
                    .id("agents-manager-by-parent")
                    .flex_none()
                    .px(px(10.))
                    .py(px(4.))
                    .gap(px(6.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(if by_parent { t.border_strong } else { t.border })
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .child(
                        Icon::new(IconName::GitFork)
                            .size(px(13.))
                            .text_color(if by_parent { t.text_secondary } else { t.text_muted }),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(if by_parent { t.text } else { t.text_muted })
                            .child("By parent"),
                    )
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_by_parent(cx))),
            )
    }

    fn render_tree(&self, rows: Vec<TreeRow>, selected: Option<Selection>, t: &Tokens, cx: &mut Context<Self>) -> AnyElement {
        let mut index = 0;
        let mut list = v_flex()
            .id(ElementId::NamedInteger("agents-manager-tree".into(), self.content_generation))
            .flex_1()
            .min_h_0()
            .w_full()
            .gap(px(2.))
            .child(column_header(t));

        if rows.is_empty() {
            let any = !self.store.read(cx).sessions().is_empty();
            let message = if any {
                "No agents match this filter."
            } else {
                "No agents are running."
            };
            let empty = v_flex()
                .w_full()
                .py(px(40.))
                .gap(px(12.))
                .items_center()
                .child(Icon::new(IconName::Bot).size(px(26.)).text_color(t.text_muted))
                .child(div().text_size(t.ui_size).text_color(t.text_secondary).child(message))
                .when(!any, |empty| {
                    empty.child(
                        agent_button("agents-manager-empty-new", "New agent", Some(IconName::Plus), ButtonKind::Plain, true, t)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.new_agent(cx))),
                    )
                });
            return list.child(empty).overflow_y_scrollbar().into_any_element();
        }

        for row in rows {
            let is_selected = selected == Some(row.key);
            let key = row.key;
            let session = row.session.clone();
            let agent: Option<Arc<str>> = match key {
                Selection::Session(_) => None,
                Selection::Subagent(_, ix) => session.read(cx).subagents().get(ix).map(|sub| Arc::from(sub.name.as_str())),
            };
            let element_id = match row.key {
                Selection::Session(id) => ElementId::NamedInteger("agents-manager-row".into(), id.as_u64()),
                Selection::Subagent(id, ix) => {
                    ElementId::NamedInteger("agents-manager-sub".into(), (id.as_u64() << 16) | ix as u64)
                }
            };
            let spring_id = match row.key {
                Selection::Session(id) => ElementId::NamedInteger("agents-manager-row-on".into(), id.as_u64()),
                Selection::Subagent(id, ix) => {
                    ElementId::NamedInteger("agents-manager-sub-on".into(), (id.as_u64() << 16) | ix as u64)
                }
            };
            let ctx_id = match row.key {
                Selection::Session(id) => ElementId::NamedInteger("agents-manager-ctx".into(), id.as_u64()),
                Selection::Subagent(id, ix) => {
                    ElementId::NamedInteger("agents-manager-sub-ctx".into(), (id.as_u64() << 16) | ix as u64)
                }
            };
            let hover = t.hover_bg;
            let rest = t.accent_tint.opacity(0.);
            let on = t.accent_tint;
            let connector = (row.depth > 0).then(|| {
                div()
                    .relative()
                    .flex_none()
                    .w(px(CONNECTOR))
                    .h(px(ROW_HEIGHT))
                    .child(div().absolute().left_0().top_0().w(px(1.)).h_full().bg(t.border_strong))
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .top(px(ROW_HEIGHT / 2.))
                            .w(px(CONNECTOR))
                            .h(px(1.))
                            .bg(t.border_strong),
                    )
            });
            let element = h_flex()
                .id(element_id)
                .w_full()
                .h(px(ROW_HEIGHT))
                .pl(px(match row.depth {
                    0 => 12.,
                    depth => NESTED_PAD + (depth - 1) as f32 * NEST_STEP,
                }))
                .pr(px(12.))
                .gap(px(10.))
                .rounded(px(9.))
                .cursor_pointer()
                .when(row.ended, |row| row.opacity(ENDED_OPACITY))
                .when(!is_selected, |row| row.hover(move |style| style.bg(hover)))
                .children(connector)
                .child(
                    div()
                        .relative()
                        .flex_none()
                        .size(px(ROW_LOGO))
                        .child(row.logo)
                        .child(
                            div()
                                .absolute()
                                .right(px(-1.))
                                .bottom(px(-1.))
                                .size(px(ROW_DOT))
                                .rounded_full()
                                .bg(row.color)
                                .border_2()
                                .border_color(t.panel_bg),
                        ),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(t.mono_font.clone())
                        .text_size(t.row_size)
                        .text_color(t.text)
                        .when(is_selected, |name| name.font_weight(FontWeight::MEDIUM))
                        .child(row.name),
                )
                .children(row.project.map(|project| div().flex_none().text_size(t.row_size).text_color(t.text_muted).child(project)))
                .child(div().flex_1())
                .child(numeric(row.cost.map(format_cost).unwrap_or_default(), COST_COLUMN, t.text, t))
                .child(numeric(row.elapsed.unwrap_or_default(), TIME_COLUMN, t.text_secondary, t))
                .child(numeric(row.tokens, TOKENS_COLUMN, t.text_secondary, t))
                .child(
                    h_flex()
                        .flex_none()
                        .w(px(CONTEXT_COLUMN))
                        .justify_end()
                        .child(context_bar(ctx_id, row.context, CONTEXT_BAR, t)),
                )
                .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                    this.selected = Some(key);
                    cx.notify();
                    if event.click_count() >= 2 {
                        this.hide(cx);
                        cx.emit(AgentsManagerEvent::OpenAgent(session.clone(), agent.clone()));
                    }
                }))
                .with_spring(
                    spring_id,
                    SpringAnimation::new(motion::spring_move()).to(is_selected),
                    move |row, phase| row.bg(phase.interpolate_clamped(rest, on)),
                );
            list = list.child(self.enter(element, &mut index, cx));
        }
        list.overflow_y_scrollbar().into_any_element()
    }

    fn render_detail(&self, detail: Option<Detail>, t: &Tokens) -> AnyElement {
        let Some(detail) = detail else {
            return detail_empty("Select an agent to see what it is doing.", t);
        };
        let body = v_flex()
            .w_full()
            .gap(px(11.))
            .child(
                h_flex()
                    .min_w_0()
                    .gap(px(10.))
                    .child(detail.logo)
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_family(t.mono_font.clone())
                            .text_size(px(DETAIL_TITLE_SIZE))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text)
                            .child(detail.name),
                    )
                    .child(status_pill(detail.label, detail.color, t)),
            )
            .children(detail.task.map(|task| detail_row("Task", task, false, t)))
            .children(detail.project.map(|project| detail_row("Project", project, false, t)))
            .children(detail.model.map(|(logo, model)| {
                detail_line(
                    "Model",
                    h_flex()
                        .min_w_0()
                        .gap(px(6.))
                        .child(logo)
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(t.mono_font.clone())
                                .text_size(t.row_size)
                                .text_color(t.text)
                                .child(model),
                        ),
                    t,
                )
            }))
            .children(detail.now.map(|now| detail_row("Now", now, false, t)))
            .child(detail_row("Usage", detail.usage, true, t))
            .children(detail.lineage.map(|(logo, parent)| {
                detail_line(
                    "Lineage",
                    h_flex()
                        .min_w_0()
                        .gap(px(6.))
                        .child(div().flex_none().text_size(t.row_size).text_color(t.text_muted).child("spawned by"))
                        .child(logo)
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(t.mono_font.clone())
                                .text_size(t.row_size)
                                .text_color(t.text)
                                .child(parent),
                        ),
                    t,
                )
            }))
            .children(detail.failure.map(|failure| {
                detail_line(
                    "Error",
                    div().flex_1().min_w_0().text_size(t.row_size).text_color(t.danger).child(failure),
                    t,
                )
            }))
            .children(detail.interrupted.map(|(session, title, text)| {
                v_flex()
                    .w_full()
                    .gap(px(8.))
                    .p(px(12.))
                    .rounded(px(10.))
                    .bg(t.warning.opacity(0.1))
                    .border_1()
                    .border_color(t.warning.opacity(0.4))
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .child(Icon::new(IconName::CirclePause).size(px(14.)).text_color(t.warning))
                            .child(div().text_size(t.ui_size).font_weight(FontWeight::MEDIUM).text_color(t.text).child(title)),
                    )
                    .child(div().text_size(t.status_size).text_color(t.text_secondary).child(text))
                    .child(
                        h_flex().child(
                            agent_button("agents-manager-resume", "Resume", None, ButtonKind::Warning, true, t)
                                .relative()
                                .on_click(move |_, _, cx| crate::ai::queue::resume_or_wait(&session, cx))
                                .child(crate::panes::agent::guard_probe("manager-resume")),
                        ),
                    )
            }))
            .children(detail.approval.map(|(session, (approval, title, text, options))| {
                let mut first_allow = true;
                v_flex()
                    .w_full()
                    .gap(px(8.))
                    .p(px(12.))
                    .rounded(px(10.))
                    .bg(t.warning.opacity(0.1))
                    .border_1()
                    .border_color(t.warning.opacity(0.4))
                    .child(
                        h_flex()
                            .gap(px(6.))
                            .child(Icon::new(IconName::CircleAlert).size(px(14.)).text_color(t.warning))
                            .child(div().text_size(t.ui_size).font_weight(FontWeight::MEDIUM).text_color(t.text).child(title)),
                    )
                    .children(text.map(|text| {
                        div()
                            .font_family(t.mono_font.clone())
                            .text_size(t.status_size)
                            .text_color(t.text_secondary)
                            .child(text)
                    }))
                    .child(h_flex().flex_wrap().gap(px(6.)).children(options.into_iter().enumerate().map(
                        |(n, (option, label, kind))| {
                            let allow = matches!(
                                kind,
                                ApprovalKind::AllowOnce | ApprovalKind::AllowAlways | ApprovalKind::Choice
                            );
                            let style = if allow && first_allow {
                                first_allow = false;
                                ButtonKind::Warning
                            } else {
                                ButtonKind::Plain
                            };
                            let session = session.clone();
                            let approval = approval.clone();
                            agent_button(("agents-manager-answer", n), label, None, style, true, t).on_click(
                                move |_, _, cx| {
                                    let approval = approval.clone();
                                    let option = option.clone();
                                    session.update(cx, |session, cx| session.respond(approval, option, cx));
                                },
                            )
                        },
                    )))
            }));

        // The context window, pinned to the bottom.
        let context = detail.context.map(|used| {
            let fraction = used.clamp(0., 1.);
            let fill = if fraction > 0.8 { t.warning } else { t.text_secondary };
            h_flex()
                .w_full()
                .gap(px(10.))
                .child(
                    div()
                        .flex_none()
                        .w(px(DETAIL_BAR))
                        .h(px(6.))
                        .rounded(px(3.))
                        .bg(t.border)
                        .overflow_hidden()
                        .child(div().h_full().rounded(px(3.)).bg(fill).with_spring(
                            "agents-manager-detail-ctx",
                            SpringAnimation::new(motion::spring_move()).to(px(DETAIL_BAR * fraction)),
                            |bar, width| bar.w(width),
                        )),
                )
                .child(
                    div()
                        .font_family(t.mono_font.clone())
                        .text_size(t.status_size)
                        .text_color(t.text_secondary)
                        .child(SharedString::from(format!("{:.0}%", fraction * 100.))),
                )
        });
        v_flex()
            .id("agents-manager-detail")
            .size_full()
            .px(px(20.))
            .py(px(18.))
            .gap(px(11.))
            .child(body)
            .child(div().flex_1())
            .children(context)
            .overflow_y_scrollbar()
            .into_any_element()
    }

    /// Kill ......... Close  Open transcript.
    fn render_footer(&self, selection: Option<Selection>, t: &Tokens, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let can_kill = matches!(selection, Some(Selection::Session(_)));
        let can_open = selection.is_some();

        let kill_hover = t.danger.opacity(0.08);
        let kill = h_flex()
            .id("agents-manager-kill")
            .flex_none()
            .px(px(11.))
            .py(px(5.))
            .gap(px(6.))
            .rounded(px(8.))
            .border_1()
            .border_color(t.danger.opacity(0.4))
            .text_size(t.row_size)
            .text_color(t.danger)
            .child(Icon::new(IconName::Square).size(px(13.)).text_color(t.danger))
            .child("Kill")
            .map(|button| {
                if can_kill {
                    button
                        .cursor_pointer()
                        .hover(move |style| style.bg(kill_hover))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.kill(cx)))
                } else {
                    button.opacity(0.45)
                }
            });

        let close_hover = t.hover_bg;
        let close = div()
            .id("agents-manager-close")
            .flex_none()
            .px(px(14.))
            .py(px(7.))
            .rounded(px(10.))
            .cursor_pointer()
            .text_size(px(13.5))
            .text_color(t.text_secondary)
            .hover(move |style| style.bg(close_hover))
            .child("Close")
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.dismiss(cx)));

        let go_hover = t.text.opacity(0.88);
        let go = div()
            .id("agents-manager-go")
            .flex_none()
            .px(px(16.))
            .py(px(7.))
            .rounded(px(10.))
            .bg(t.text)
            .text_size(px(13.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(t.panel_bg)
            .child("Open transcript")
            .map(|button| {
                if can_open {
                    button
                        .cursor_pointer()
                        .hover(move |style| style.bg(go_hover))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.open(cx)))
                } else {
                    button.opacity(0.45)
                }
            });

        h_flex()
            .flex_none()
            .h(px(FOOTER_HEIGHT))
            .pl(px(20.))
            .pr(px(16.))
            .gap(px(8.))
            .border_t_1()
            .border_color(t.border)
            .child(kill)
            .child(div().flex_1())
            .child(close)
            .child(go)
    }
}

impl Render for AgentsManager {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.restore_pending && self.visibility != Visibility::Open {
            self.restore_pending = false;
            if let Some(previous) = self.restore_focus.take() {
                let own = self.focus_handle.clone();
                window.defer(cx, move |window, cx| {
                    if own.contains_focused(window, cx) {
                        previous.focus(window, cx);
                    }
                });
            }
        }
        if self.visibility == Visibility::Hidden {
            return div().into_any_element();
        }

        let t = tokens(cx);
        let now = Instant::now();
        let open = self.visibility == Visibility::Open;
        let viewport = window.viewport_size();
        let margin = SHEET_MARGIN * 2.;
        let width = SHEET_WIDTH.min(viewport.width.as_f32() - margin).max(0.);
        let height = SHEET_HEIGHT.min(viewport.height.as_f32() - margin).max(0.);

        // Read everything the lists and details show before building
        // listeners (they need `cx` mutably).
        let entries = self.entries(cx);
        let current = self.current(&entries);
        let selection = current.as_ref().map(|(key, _)| *key);
        let (rows, counts, detail) = {
            let store = self.store.read(cx);
            let sessions = store.sessions();
            let projects = open_projects(cx);

            let rows: Vec<TreeRow> = entries
                .iter()
                .filter_map(|entry| {
                    let session = entry.session.read(cx);
                    Some(match entry.key {
                        Selection::Session(_) => {
                            let usage = session.usage();
                            // Waiting for a free slot, it has not started: no time yet.
                            let waiting = held(&entry.session, cx);
                            TreeRow {
                                key: entry.key,
                                session: entry.session.clone(),
                                depth: entry.depth,
                                logo: agent_logo(session.info(), px(ROW_LOGO), &t),
                                name: crate::tasks::title_of(&entry.session, cx),
                                project: project_of(session.cwd(), &projects),
                                color: if waiting { t.text_muted } else { session_color(session, &t) },
                                ended: is_ended(session.status()),
                                cost: usage.cost_usd,
                                elapsed: (!waiting).then(|| format_elapsed(now.saturating_duration_since(session.started_at()))),
                                tokens: format_tokens(total_tokens(usage)),
                                context: usage.context_used,
                            }
                        }
                        Selection::Subagent(_, ix) => {
                            let sub = session.subagents().get(ix)?;
                            TreeRow {
                                key: entry.key,
                                session: entry.session.clone(),
                                depth: entry.depth,
                                logo: worker_logo(session.info(), sub, px(ROW_LOGO), &t),
                                name: SharedString::from(sub.name.clone()),
                                project: None,
                                color: status_color(&sub.status, &t),
                                ended: is_ended(&sub.status),
                                cost: sub.usage.cost_usd,
                                elapsed: session.subagent_span(&sub.id).map(|(start, end)| {
                                    format_elapsed(end.unwrap_or(now).saturating_duration_since(start))
                                }),
                                tokens: format_tokens(total_tokens(&sub.usage)),
                                context: sub.usage.context_used,
                            }
                        }
                    })
                })
                .collect();

            // The sidebar counts every agent: sessions and their subagents.
            let mut counts = [0usize; Filter::ALL.len()];
            for entity in sessions {
                let session = entity.read(cx);
                let waiting = held(entity, cx);
                for (count, filter) in counts.iter_mut().zip(Filter::ALL) {
                    if filter.matches(session.status(), session.needs_you(), waiting) {
                        *count += 1;
                    }
                    *count += session
                        .subagents()
                        .iter()
                        .filter(|sub| filter.matches(&sub.status, false, false))
                        .count();
                }
            }

            let detail = current.as_ref().and_then(|(key, entity)| {
                let session = entity.read(cx);
                let info = session.info();
                Some(match *key {
                    Selection::Session(_) => {
                        let usage = session.usage();
                        let (current_model, models) = session.models();
                        let model = current_model.as_ref().map(|current| {
                            let name = models
                                .iter()
                                .find(|model| model.id == *current)
                                .map_or_else(|| SharedString::from(current.to_string()), |model| {
                                    SharedString::from(model.name.to_string())
                                });
                            (agent_logo(info, px(16.), &t), name)
                        });
                        let tools = session.items().iter().filter(|item| matches!(item, Item::Tool(_))).count();
                        let waiting = crate::ai::queue::waiting_prompt(entity, cx);
                        let active = match waiting {
                            Some(_) => "not started".to_string(),
                            None => format!("{} active", format_elapsed(now.saturating_duration_since(session.started_at()))),
                        };
                        let usage_line = format!(
                            "{} · {active} · {tools} tools · {} tok",
                            format_cost(usage.cost_usd.unwrap_or(0.)),
                            format_tokens(total_tokens(usage))
                        );
                        let now_line = if waiting.is_some() { SharedString::from(crate::ai::queue::label_of(entity, cx)) } else { activity_line(session) };
                        Detail {
                            logo: agent_logo(info, px(28.), &t),
                            name: crate::tasks::title_of(entity, cx),
                            label: if waiting.is_some() { "waiting" } else { activity_label(session) },
                            color: if waiting.is_some() { t.text_muted } else { session_color(session, &t) },
                            task: waiting.as_deref().map(clip_task).or_else(|| {
                                session.items().iter().find_map(|item| match item {
                                    Item::User { text, .. } if !crate::panes::agent::turns::is_injected(text) => Some(clip_task(text)),
                                    _ => None,
                                })
                            }),
                            project: project_of(session.cwd(), &projects),
                            model,
                            now: (!now_line.is_empty()).then_some(now_line),
                            usage: usage_line.into(),
                            lineage: None,
                            failure: match session.status() {
                                Status::Failed(reason) => Some(SharedString::from(reason.to_string())),
                                _ => None,
                            },
                            interrupted: session.interruption().map(|cut| {
                                (entity.clone(), "Interrupted when dove closed".into(), format!("{}.", cut.hint()).into())
                            }),
                            approval: session.approval().map(|approval| {
                                (
                                    entity.clone(),
                                    (
                                        approval.id.clone(),
                                        SharedString::from(approval.title.clone()),
                                        approval.detail.clone().map(SharedString::from),
                                        approval
                                            .options
                                            .iter()
                                            // "Other…" needs a field: the chat and Needs you take it.
                                            .filter(|option| option.kind != ApprovalKind::Typed)
                                            .map(|option| {
                                                (option.id.clone(), SharedString::from(option.label.clone()), option.kind)
                                            })
                                            .collect(),
                                    ),
                                )
                            }),
                            context: usage.context_used,
                        }
                    }
                    Selection::Subagent(_, ix) => {
                        let sub = session.subagents().get(ix)?;
                        let usage_line = format!(
                            "{} · {} tok",
                            format_cost(sub.usage.cost_usd.unwrap_or(0.)),
                            format_tokens(total_tokens(&sub.usage))
                        );
                        Detail {
                            logo: worker_logo(info, sub, px(28.), &t),
                            name: SharedString::from(sub.name.clone()),
                            label: status_word(&sub.status),
                            color: status_color(&sub.status, &t),
                            task: (!sub.task.is_empty()).then(|| clip_task(&sub.task)),
                            project: project_of(session.cwd(), &projects),
                            model: None,
                            now: None,
                            usage: usage_line.into(),
                            lineage: Some((agent_logo(info, px(16.), &t), crate::tasks::title_of(entity, cx))),
                            failure: match &sub.status {
                                Status::Failed(reason) => Some(SharedString::from(reason.to_string())),
                                _ => None,
                            },
                            // One action on its lead: never one per worker.
                            interrupted: session.interruption().filter(|_| sub.status == Status::Interrupted).map(|cut| {
                                (
                                    entity.clone(),
                                    "Interrupted when dove closed".into(),
                                    format!("It resumes with {}: {}.", crate::tasks::title_of(entity, cx), lower_first(&cut.hint())).into(),
                                )
                            }),
                            approval: None,
                            context: sub.usage.context_used,
                        }
                    }
                })
            });
            (rows, counts, detail)
        };

        let header = self.render_header(now, &t, cx);
        let sidebar = self.render_sidebar(counts, &t, cx);
        let bar = self.render_bar(&t, cx);
        let list = self.render_tree(rows, selection, &t, cx);
        let detail = self.render_detail(detail, &t);
        let footer = self.render_footer(selection, &t, cx);

        let sheet = v_flex()
            .id("agents-manager")
            .relative()
            .w(px(width))
            .h(px(height))
            .rounded(t.radius_sheet)
            .bg(t.sheet_bg)
            .border_1()
            .border_color(t.glass_border)
            .shadow(t.sheet_shadows())
            .overflow_hidden()
            .text_color(t.text)
            .font_family(t.ui_font.clone())
            .line_height(relative(LINE_HEIGHT))
            .when(open, |sheet| sheet.occlude())
            .child(header)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .child(sidebar)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .p(px(12.))
                            .gap(px(2.))
                            .child(bar)
                            .child(list),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(DETAIL_WIDTH))
                            .h_full()
                            .bg(t.raised_bg.opacity(0.3))
                            .border_l_1()
                            .border_color(t.border)
                            .child(detail),
                    ),
            )
            .child(footer);

        let (rise, rise_from, spring) = if open {
            (px(0.), px(RISE_FROM), motion::spring_pop())
        } else {
            (px(RISE_FROM / 2.), px(0.), motion::spring_move())
        };
        let sheet = sheet.with_spring(
            ("agents-manager-rise", self.generation),
            SpringAnimation::new(spring).to(rise).from(rise_from),
            |sheet, top| sheet.top(top),
        );

        let fade = motion::duration(if open { FADE_IN } else { FADE_OUT }, cx).max(Duration::from_millis(1));
        div()
            .id("agents-manager-overlay")
            .absolute()
            .inset_0()
            .track_focus(&self.focus_handle)
            .capture_key_down(cx.listener(Self::on_key_down))
            .child(
                div()
                    .id("agents-manager-scrim")
                    .absolute()
                    .inset_0()
                    .bg(t.scrim)
                    .when(open, |scrim| {
                        scrim.occlude().on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _, cx| this.dismiss(cx)),
                        )
                    }),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(sheet),
            )
            .with_animation(
                ("agents-manager-fade", self.generation),
                Animation::new(fade),
                move |overlay, t| {
                    let eased = 1. - (1. - t).powi(5);
                    overlay.opacity(if open { eased } else { 1. - eased })
                },
            )
            .into_any_element()
    }
}

/// The session (or subagent) is gone: exited or failed.
fn is_ended(status: &Status) -> bool {
    matches!(status, Status::Failed(_) | Status::Exited)
}

/// The task waits for a free slot (Settings › Agents › Tasks at once): it
/// has not started.
fn held(session: &Entity<AgentSession>, cx: &App) -> bool {
    crate::ai::queue::waiting_prompt(session, cx).is_some()
}

/// Every window's open projects: name, folder, and the folder of its task
/// worktrees.
pub(crate) fn open_projects(cx: &App) -> Vec<(SharedString, PathBuf, PathBuf)> {
    crate::projects::open_roots(cx)
        .into_iter()
        .map(|root| (crate::pages::settings::kit::project_name(&root), crate::shell::branches::task_trees(&root), root))
        .collect()
}

/// The name of the project work in `cwd` is on: in its folder or one of its
/// task worktrees, the innermost project when they nest.
pub(crate) fn project_of(cwd: &Path, projects: &[(SharedString, PathBuf, PathBuf)]) -> Option<SharedString> {
    projects
        .iter()
        .filter(|(_, trees, root)| crate::tasks::belongs(Some(root), Some(trees), cwd))
        .max_by_key(|(_, _, root)| root.as_os_str().len())
        .map(|(name, ..)| name.clone())
}

/// `text` with its first letter in lower case, to go on a sentence.
fn lower_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// A subagent's status as the design's lower-case pill word.
fn status_word(status: &Status) -> &'static str {
    match status {
        Status::Starting => "starting",
        Status::Idle => "idle",
        Status::Working => "working",
        Status::NeedsYou => "needs you",
        Status::Done => "done",
        Status::Interrupted => "interrupted",
        Status::Failed(_) => "failed",
        Status::Exited => "exited",
    }
}

/// The header's total agent time: `58s`, `9m 40s`, `1h 05m`.
fn format_total(elapsed: Duration) -> SharedString {
    let secs = elapsed.as_secs();
    if secs < 60 {
        format!("{secs}s").into()
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60).into()
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60).into()
    }
}

/// A task line: the prompt's first paragraph, at most [`MAX_TASK`] characters.
fn clip_task(text: &str) -> SharedString {
    let text = text.trim();
    let text = text.split("\n\n").next().unwrap_or_default();
    let text = text.char_indices().nth(MAX_TASK).map_or(text, |(end, _)| &text[..end]);
    SharedString::from(text.to_string())
}

fn nav_item(
    id: impl Into<ElementId>,
    glyph: impl IntoElement,
    label: impl Into<SharedString>,
    count: usize,
    selected: bool,
    t: &Tokens,
) -> Stateful<Div> {
    let hover = t.hover_bg;
    h_flex()
        .id(id)
        .flex_none()
        .w_full()
        .h(px(NAV_HEIGHT))
        .px(px(10.))
        .gap(px(8.))
        .rounded(px(8.))
        .cursor_pointer()
        .when(selected, |item| item.bg(t.accent_tint))
        .when(!selected, |item| item.hover(move |style| style.bg(hover)))
        .child(h_flex().flex_none().justify_center().child(glyph))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(t.ui_size)
                .text_color(t.text)
                .when(selected, |label| label.font_weight(FontWeight::MEDIUM))
                .child(Into::<SharedString>::into(label)),
        )
        .child(
            div()
                .flex_none()
                .font_family(t.mono_font.clone())
                .text_size(t.status_size)
                .text_color(t.text_muted)
                .child(SharedString::from(count.to_string())),
        )
}

fn column_header(t: &Tokens) -> Div {
    let column = |label: &'static str, width: f32| {
        div()
            .flex_none()
            .w(px(width))
            .text_right()
            .text_size(t.status_size)
            .text_color(t.text_muted)
            .child(label)
    };
    h_flex()
        .flex_none()
        .w_full()
        .h(px(28.))
        .px(px(12.))
        .gap(px(10.))
        .child(div().flex_1().text_size(t.status_size).text_color(t.text_muted).child("Agent"))
        .child(column("Cost", COST_COLUMN))
        .child(column("Time", TIME_COLUMN))
        .child(column("Tok", TOKENS_COLUMN))
        .child(column("Ctx", CONTEXT_COLUMN))
}

/// A right-aligned mono column cell.
fn numeric(text: SharedString, width: f32, color: Hsla, t: &Tokens) -> Div {
    div()
        .flex_none()
        .w(px(width))
        .text_right()
        .font_family(t.mono_font.clone())
        .text_size(px(12.))
        .text_color(color)
        .child(text)
}

/// A detail line: the muted 86px label, then `value`.
fn detail_line(label: &'static str, value: impl IntoElement, t: &Tokens) -> Div {
    h_flex()
        .w_full()
        .items_start()
        .gap(px(14.))
        .child(
            div()
                .flex_none()
                .w(px(DETAIL_LABEL))
                .text_size(t.row_size)
                .text_color(t.text_muted)
                .child(label),
        )
        .child(div().flex_1().min_w_0().child(value))
}

fn detail_row(label: &'static str, value: SharedString, mono: bool, t: &Tokens) -> Div {
    detail_line(
        label,
        div()
            .text_size(t.row_size)
            .when(mono, |value| value.font_family(t.mono_font.clone()))
            .text_color(t.text)
            .child(value),
        t,
    )
}

fn detail_empty(message: &'static str, t: &Tokens) -> AnyElement {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .text_size(t.row_size)
        .text_color(t.text_muted)
        .child(message)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    // `super::*` brings in `gpui::test` (through `gpui_kit::*`); these are
    // plain tests.
    use std::prelude::rust_2024::test;

    #[test]
    fn totals_read_like_the_header() {
        assert_eq!(format_total(Duration::from_secs(580)).to_string(), "9m 40s");
        assert_eq!(format_total(Duration::from_secs(42)).to_string(), "42s");
        assert_eq!(format_total(Duration::from_secs(3900)).to_string(), "1h 05m");
    }

    #[test]
    fn tasks_keep_the_first_paragraph() {
        assert_eq!(clip_task("Batch submits.\n\nMore detail").to_string(), "Batch submits.");
        assert_eq!(clip_task(&"x".repeat(500)).len(), MAX_TASK);
    }

    #[test]
    fn filters_follow_status_and_needs_you() {
        assert!(Filter::Running.matches(&Status::Working, false, false));
        assert!(!Filter::Running.matches(&Status::Working, true, false));
        assert!(Filter::NeedsYou.matches(&Status::Working, true, false));
        assert!(Filter::Done.matches(&Status::Idle, false, false));
        assert!(Filter::Ended.matches(&Status::Exited, false, false));
        assert!(!Filter::Ended.matches(&Status::Done, false, false));
        // Interrupted is not ended, failed or done: it waits for Resume.
        assert!(Filter::NeedsYou.matches(&Status::Interrupted, false, false));
        for filter in [Filter::Running, Filter::Done, Filter::Ended] {
            assert!(!filter.matches(&Status::Interrupted, false, false), "{filter:?}");
        }
    }

    #[test]
    fn a_task_waiting_for_a_free_slot_is_waiting_never_done() {
        // Held, it is idle: it has not started.
        let passes: Vec<Filter> = Filter::ALL.into_iter().filter(|filter| filter.matches(&Status::Idle, false, true)).collect();
        assert_eq!(passes, [Filter::All, Filter::Waiting]);
        assert!(!Filter::Waiting.matches(&Status::Idle, false, false), "an idle task that started is not waiting");
        assert!(!Filter::Waiting.matches(&Status::Working, false, false));
    }

    #[test]
    fn a_task_is_labelled_with_the_project_it_works_on() {
        let p = |path: &str| PathBuf::from(path);
        let projects = vec![
            (SharedString::from("tiny-git"), p("/data/task-trees/tiny-git-165da611"), p("/projects/tiny-git")),
            (SharedString::from("lisp"), p("/data/task-trees/lisp-0000beef"), p("/projects/lisp")),
        ];
        assert_eq!(project_of(&p("/projects/lisp/src"), &projects).as_deref(), Some("lisp"));
        assert_eq!(project_of(&p("/data/task-trees/tiny-git-165da611/task-implement-tiny"), &projects).as_deref(), Some("tiny-git"), "a task worktree is its project's");
        assert_eq!(project_of(&p("/elsewhere"), &projects), None);
    }
}
