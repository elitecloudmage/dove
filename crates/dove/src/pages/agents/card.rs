//! A task's card: its title and age, its agents and what they do, the
//! request it waits on (answered right there), its plan's steps and how
//! full its context is; a done task's smaller card with what it came to.

use gpui_kit::assets::IconName;
use gpui_kit::component::{Icon, Sizable as _, input::{Input, Textarea}};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{
    AgentsPage, ALLOWED_FOR, Pending, Phase, Popup,
    board::{self, Day},
    history::Past,
};
use crate::{
    kit::{Btn, Control as _, Role, StepState, ring, role_icon, skeleton, steps},
    tasks::{AgentLine, Column, Outcome, TaskSummary},
    theme::{Tokens, with_alpha},
};

/// How much of a worker's brief its row on a card shows.
const SUMMARY_CHARS: usize = 120;

/// A task with what its card shows beyond the summary.
#[derive(Clone)]
pub(crate) struct Card {
    pub id: EntityId,
    pub task: TaskSummary,
    pub pending: Option<Pending>,
    /// Tests the task's latest run passed and failed.
    pub tests: Option<(usize, usize)>,
    /// What a failed run printed ("error[E0433]: …"), under the failure.
    pub failed: Option<String>,
    /// How far its compaction is, while it compacts.
    pub compacting: Option<Compacting>,
    pub phase: Phase,
    /// Its agents as the card lists them, each with whether it is drawn
    /// lit (it works, or has lines for you to keep): the one whose request
    /// the card shows is in the request instead.
    pub agents: Vec<(AgentLine, bool)>,
    /// The day it last did something (finished, for a done task).
    pub day: Day,
    /// When it started: its chat's creation, else its start in this run.
    pub started: std::time::SystemTime,
    /// When it last did something: its chat's last change, else its last
    /// event in this run.
    pub finished: std::time::SystemTime,
    /// Why its agents wait on the provider, with the notice saying so,
    /// while its lead retries.
    pub stall: Option<(board::Stall, String)>,
}

/// A compaction under way, as the card shows it: "Compacting · 212
/// messages", the time left and a bar.
#[derive(Clone)]
pub(crate) struct Compacting {
    pub turns: usize,
    /// The messages the notes condense; 0 until the runtime said.
    pub messages: usize,
    /// How far the notes are, 0..=1; `None` before they start to stream.
    pub done: Option<f32>,
    pub left: Option<std::time::Duration>,
}

/// How a card is marked.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mark {
    None,
    Hovered,
    /// The arrow keys are on it.
    Selected,
    /// Its task is open on the right.
    Open,
    /// Just allowed: it left Needs you.
    Allowed,
}

impl AgentsPage {
    fn mark(&self, card: &Card) -> Mark {
        if self.open.as_ref().is_some_and(|open| open.session.entity_id() == card.id) {
            Mark::Open
        } else if self.allowed.get(&card.id).is_some_and(|at| at.elapsed() < ALLOWED_FOR) && card.task.column != Column::NeedsYou {
            Mark::Allowed
        } else if self.keyboard && self.selected == Some(card.id) {
            Mark::Selected
        } else if self.hovered == Some(card.id) {
            Mark::Hovered
        } else {
            Mark::None
        }
    }

    /// The card of a task that is not done.
    pub(super) fn render_card(&self, card: &Card, cx: &mut Context<Self>) -> AnyElement {
        let t = crate::theme::tokens(cx);
        let mark = self.mark(card);
        let task = &card.task;
        let session = task.session.clone();
        let id = card.id;
        let hovered = self.hovered == Some(id);
        let working = task.column == Column::Working;
        let banner = match (mark, card.phase) {
            (Mark::Allowed, _) => Some((IconName::Check, t.green, "Allowed · moved from Needs you")),
            // "Pause all agents" (or one paused by name) from its ⋯ menu.
            _ if !crate::tasks::paused(&session, cx).is_empty() => Some((IconName::Pause, t.text_muted, "Paused by you · Resume agents in ⋯")),
            // Held before it began (the budget), it isn't planning yet.
            (_, Phase::Planning) if working && card.stall.is_none() => Some((IconName::Sparkles, t.purple, "Planning · splitting it into steps")),
            _ => None,
        };
        let section = self.render_section(card, &t, cx);
        // A flow task: its flow and step, what the flow asks you or why it
        // paused, drawn by flow_runs (frames 150201, 151255).
        let flow_line = crate::flow_runs::task::card_flow_line(&session, cx);
        let paused = crate::flow_runs::paused::card_line(&session, cx);
        let flow_section = crate::flow_runs::task::card_ask(&session, cx).or_else(|| crate::flow_runs::paused::card_foot(&session, cx));
        let section = if paused.is_some() || flow_section.is_some() { None } else { section };
        let ready = task.column == Column::ReadyToReview && section.is_none() && flow_section.is_none();
        let mut body = div()
            .id(("task-card", id.as_u64()))
            .flex()
            .flex_col()
            .flex_none()
            .w_full()
            .gap(px(9.))
            .pt(px(11.))
            .pb(px(11.))
            .px(px(12.))
            .rounded(px(10.))
            .cursor_pointer()
            // Screen readers hear the task; the keys' card is the chosen one.
            .role(gpui_kit::accesskit::Role::Button)
            .aria_label(format!("Task: {}", task.title))
            .aria_selected(matches!(mark, Mark::Selected | Mark::Open))
            .map(|this| match mark {
                Mark::Open => this.bg(with_alpha(t.blue, 0x12)).border(px(1.5)).border_color(t.blue),
                Mark::Selected => this
                    .bg(t.raised_bg)
                    .border(px(1.5))
                    .border_color(t.blue)
                    .shadow(vec![BoxShadow { color: with_alpha(t.blue, 0x55), offset: point(px(0.), px(0.)), blur_radius: px(0.), spread_radius: px(3.), inset: false }]),
                Mark::Allowed => this.bg(t.raised_bg).border(px(1.5)).border_color(with_alpha(t.green, 0x99)),
                Mark::Hovered => this.bg(t.raised_bg.blend(t.veil(0x08))).border_1().border_color(t.veil(0x24)),
                Mark::None => this.bg(t.raised_bg).border_1().border_color(t.veil(0x12)),
            })
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    this.hovered = Some(id);
                } else if this.hovered == Some(id) {
                    this.hovered = None;
                }
                cx.notify();
            }))
            .on_click(cx.listener({
                let session = session.clone();
                move |this, _: &ClickEvent, window, cx| this.open_task(session.clone(), window, cx)
            }))
            .when_some(banner, |this, (icon, color, label)| {
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(Icon::new(icon).size(px(13.)).text_color(color))
                        .child(div().text_size(px(11.5)).text_color(color).child(label)),
                )
            })
            .when_some(paused, |this, line| {
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(Icon::new(IconName::TriangleAlert).size(px(12.)).text_color(t.red))
                        .child(div().text_size(px(11.5)).text_color(t.red).child(line)),
                )
            })
            // Another task changes the same working tree.
            .when_some(task.shares_folder.clone().filter(|_| working), |this, other| {
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(Icon::new(IconName::TriangleAlert).size(px(12.)).text_color(t.warning))
                        .child(div().text_size(px(11.5)).text_color(t.warning).truncate().child(crate::tasks::shares_folder_line(&other))),
                )
            })
            .child(self.render_top(card, hovered, &t, cx));
        match card.phase {
            Phase::Queued => {
                body = body.child(div().text_size(px(12.)).text_color(t.text_muted).child(crate::ai::queue::label_of(&session, cx)));
                // Kept from before dove closed: it waits for you.
                if crate::ai::queue::parked(&session, cx) {
                    let start = session.clone();
                    body = body.child(
                        Btn::new(SharedString::from(format!("start-kept-{}", session.entity_id())), "Start")
                            .small()
                            .primary()
                            .on_click(move |_, _, cx| crate::ai::queue::start_now(&start, cx)),
                    );
                }
            }
            Phase::Planning if working && card.stall.is_some() => {
                let line = card.stall.as_ref().map(|(stall, _)| format!("Paused · {}", stall.reason())).unwrap_or_default();
                body = body.child(div().text_size(px(12.)).text_color(t.text_muted).child(line));
            }
            Phase::Answering if working => {
                let line = match &card.stall {
                    Some((stall, _)) => format!("Paused · {}", stall.reason()),
                    None => "Answering · no agents needed".to_string(),
                };
                body = body.child(div().text_size(px(12.)).text_color(t.text_muted).child(line));
            }
            // Its lead edits files or runs commands itself; a user's flow
            // says its flow and step instead.
            Phase::Alone if working && flow_line.is_none() => {
                let line = match &card.stall {
                    Some((stall, _)) => format!("Paused · {}", stall.reason()),
                    None => {
                        let s = session.read(cx);
                        crate::tasks::alone_line(s.items(), |id| s.running_for(id))
                    }
                };
                body = body.child(div().text_size(px(12.)).text_color(t.text_muted).child(line));
            }
            Phase::Planning if working => {
                body = body.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(skeleton(("plan-a", id.as_u64()), px(220.).into(), 8., &t, cx))
                        .child(skeleton(("plan-b", id.as_u64()), px(160.).into(), 8., &t, cx)),
                );
            }
            _ if flow_line.is_some() => {
                body = body.children(flow_line);
            }
            _ => {
                body = body.children(card.agents.iter().enumerate().map(|(row, (agent, lit))| self.render_agent(card, row, agent, *lit, &t, cx)));
            }
        }
        // Servers its agents left running, for the user to open: they run
        // on until its chat closes, so a finished task says so, with Stop.
        if !working {
            body = body.children(crate::servers::card_line(&session, cx));
        }
        if ready {
            body = body.child(self.render_ready(card, &t, cx));
        } else {
            body = body.children(section);
            match flow_section {
                Some(flow_section) => body = body.child(flow_section),
                None => body = body.child(render_foot(card, &t)),
            }
        }
        body.into_any_element()
    }

    /// Title and age; on hover, Open in Code and ⋯ in the age's place.
    fn render_top(&self, card: &Card, hovered: bool, t: &Tokens, cx: &mut Context<Self>) -> Div {
        let session = card.task.session.clone();
        let title = match self.renaming.as_ref().filter(|(id, ..)| *id == card.id) {
            Some((_, input, _)) => div()
                .flex_1()
                .min_w_0()
                .child(Input::new(input).appearance(false).px_0().py_0().text_size(px(13.)))
                .into_any_element(),
            // One line: hovering swaps the age for wider buttons, and a title
            // that wrapped then would move the whole card (and a menu open
            // on it) under the mouse.
            None => div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(13.))
                .line_height(px(18.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(t.text)
                .child(card.task.title.clone())
                .into_any_element(),
        };
        let right = if hovered {
            let more = session.clone();
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(2.))
                .child(
                    div()
                        .id("open-in-code")
                        .control(gpui_kit::accesskit::Role::Button, "Open in Code", t)
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .pt(px(1.))
                        .pb(px(1.))
                        .pl(px(5.))
                        .pr(px(6.))
                        .rounded(px(5.))
                        .bg(t.veil(0x14))
                        .hover(|this| this.bg(t.veil(0x24)))
                        .child(Icon::new(IconName::FileText).size(px(13.)).text_color(t.text_secondary))
                        .child(div().text_size(px(11.5)).text_color(t.text_secondary).child("Open in Code"))
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            this.open_in_code(session.clone(), window, cx)
                        })),
                )
                .child(more_button(card.id, matches!(self.popup, Some(Popup::CardMenu { ref session, .. }) if session.entity_id() == card.id), t, cx.listener(
                    move |this, event: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        this.popup = Some(Popup::CardMenu { session: more.clone(), anchor: event.position() });
                        cx.notify();
                    },
                )))
                .into_any_element()
        } else {
            age(crate::tasks::age(card.started.elapsed().unwrap_or_default(), false), t.text_muted).into_any_element()
        };
        div()
            .flex()
            .w_full()
            .gap(px(8.))
            // An answer is AI's; a task still planning isn't one yet.
            .when(card.task.answer && card.phase != Phase::Planning, |this| this.child(div().pt(px(2.)).child(role_icon(Role::Ai, 13., t))))
            .child(title)
            .child(right)
    }

    /// An agent's line, the card's `row`th: its role and what it does;
    /// hovered, what it did. Planned steps can share a name, so the row
    /// tells them apart.
    fn render_agent(&self, card: &Card, row: usize, agent: &AgentLine, lit: bool, t: &Tokens, cx: &mut Context<Self>) -> AnyElement {
        let session = card.task.session.clone();
        let name = agent.name.clone();
        let open = matches!(&self.popup, Some(Popup::Agent { session, row: open, .. }) if session.entity_id() == card.id && *open == row);
        let size = if agent.role == Role::Worker { 13. } else { 15. };
        div()
            .id(SharedString::from(format!("agent-{}-{row}", card.id.as_u64())))
            .control(gpui_kit::accesskit::Role::Button, format!("Agent {}", agent.name), t)
            .aria_expanded(open)
            .flex()
            .w_full()
            .items_center()
            .gap(px(7.))
            .rounded(px(5.))
            .when(open, |this| this.bg(t.veil(0x12)).mx(px(-4.)).px(px(4.)).py(px(2.)).my(px(-2.)))
            .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
                if *hovered && matches!(this.popup, None | Some(Popup::Agent { .. })) {
                    let anchor = window.mouse_position();
                    session.update(cx, |session, cx| {
                        // Its steps come from its own transcript: load it.
                        session.watch_worker(&name, cx);
                    });
                    this.popup = Some(Popup::Agent { session: session.clone(), agent: name.clone(), row, anchor: point(anchor.x, anchor.y + px(14.)) });
                    cx.notify();
                } else if matches!(this.popup, Some(Popup::Agent { .. })) {
                    // Close unless the pointer went on into the popover.
                    cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(std::time::Duration::from_millis(220)).await;
                        let _ = this.update(cx, |this, cx| {
                            if !this.over_popup && matches!(this.popup, Some(Popup::Agent { .. })) {
                                this.popup = None;
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                }
            }))
            .child(role_icon(agent.role, size, t))
            .child(div().flex_none().text_size(px(12.)).font_weight(FontWeight::MEDIUM).text_color(t.text).child(SharedString::from(agent.name.clone())))
            .map(|this| {
                // An agent idle while the task compacts waits for it; a
                // working task's agents wait on a provider it retries.
                let (activity, color) = match (&card.compacting, &card.stall) {
                    (Some(_), _) if !lit => (SharedString::from("paused while compacting"), t.text_muted),
                    (_, Some((stall, _))) if card.task.column == Column::Working => (SharedString::from(format!("paused · {}", stall.reason())), t.text_muted),
                    _ => (agent.activity.clone(), if lit { t.text_secondary } else { t.text_muted }),
                };
                // One line, cut short: a worker's whole brief would lay out
                // a word wide and stretch the card down the window.
                this.child(div().flex_1().min_w_0().truncate().text_size(px(12.)).text_color(color).child(board::summary(&activity, SUMMARY_CHARS)))
            })
            .into_any_element()
    }

    /// What the card asks or warns about, under a hairline: the reason after
    /// Deny, a request, a failure, compacting, or a context almost full.
    fn render_section(&self, card: &Card, t: &Tokens, cx: &mut Context<Self>) -> Option<AnyElement> {
        let task = &card.task;
        let session = task.session.clone();
        let section = |gap: f32, pt: f32| div().flex().flex_col().w_full().gap(px(gap)).pt(px(pt)).border_t_1().border_color(t.veil(0x12));
        if let Some(denied) = self.denied.get(&card.id) {
            let send = session.clone();
            let skip = session.clone();
            return Some(
                section(8., 9.)
                    .child(
                        div()
                            .flex()
                            .gap(px(6.))
                            .child(Icon::new(IconName::X).size(px(16.)).text_color(t.text_secondary))
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(px(12.))
                                    .line_height(px(17.))
                                    .text_color(t.text_secondary)
                                    .child(format!("Denied. Tell {} why, or what to do instead", denied.who)),
                            ),
                    )
                    .child(
                        div()
                            .id("deny-reason")
                            .w_full()
                            .py(px(7.))
                            .px(px(9.))
                            .rounded(px(7.))
                            .bg(t.input_bg)
                            .border(px(1.5))
                            .border_color(t.blue)
                            .on_click(|_, _, cx| cx.stop_propagation())
                            // The input's own 4px padding and 10px caret margin sit
                            // outside the text column: reach past both so the text
                            // starts 9px in and wraps where 42906's does.
                            .child(div().ml(px(-4.)).mr(px(-14.)).child(Textarea::new(&denied.input).appearance(false).xsmall().text_size(px(12.5)).line_height(px(18.)))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(div().text_size(px(11.5)).text_color(t.text_faint).child("Optional"))
                            .child(div().flex_1())
                            .child(Btn::new("skip", "Skip").on_click(cx.listener(move |this, _, window, cx| this.skip_reason(&skip, window, cx))))
                            .child(Btn::new("send", "Send").primary().on_click(cx.listener(move |this, _, window, cx| this.send_reason(&send, window, cx)))),
                    )
                    .into_any_element(),
            );
        }
        if let Some(pending) = &card.pending {
            // A call asking permission: the card every request has (149755),
            // at the card's width; clicks on it stay off the task's card.
            let approval = session.read(cx).approvals().find(|approval| approval.id == pending.id && crate::approvals::has_card(approval)).cloned();
            if let Some(request) = approval.and_then(|approval| crate::approvals::card(&session, &approval, crate::approvals::At::Board, cx)) {
                return Some(section(7., 9.).child(div().id("request-card").w_full().on_click(|_, _, cx| cx.stop_propagation()).child(request)).into_any_element());
            }
            let request = pending.id.clone();
            let who = pending.who.clone();
            // The answers wrap at the card's width: a long one goes on a line
            // of its own rather than past the card's edge.
            let mut actions = div().flex().flex_wrap().justify_end().w_full().items_center().gap(px(6.));
            if !pending.files.is_empty() {
                let open = matches!(&self.popup, Some(Popup::Files { session, .. }) if session.entity_id() == card.id);
                let card = card.clone();
                actions = actions.child(
                    Btn::new("see-files", "See files")
                        .when(open, Btn::soft)
                        .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| this.see_files(&card, event.position(), cx))),
                );
            }
            actions = actions.child(div().flex_1());
            for (ix, (option, label)) in pending.choices.iter().enumerate() {
                let option = option.clone();
                let request = request.clone();
                let session = session.clone();
                let last = ix + 1 == pending.choices.len();
                actions = actions.child(
                    Btn::new(("choice", ix), label.clone())
                        .when(last, Btn::primary)
                        .on_click(cx.listener(move |this, _, _, cx| this.choose(&session, &request, option.clone(), cx))),
                );
            }
            if pending.deny.is_some() && pending.choices.is_empty() {
                let session = session.clone();
                let request = request.clone();
                actions = actions.child(Btn::new("deny", "Deny").on_click(cx.listener(move |this, _, window, cx| {
                    this.deny(&session, &request, who.clone(), window, cx)
                })));
            }
            if pending.allow.is_some() {
                let session = session.clone();
                let request = request.clone();
                actions = actions.child(Btn::new("allow", "Allow").primary().on_click(cx.listener(move |this, _, _, cx| this.allow(&session, &request, cx))));
            }
            return Some(
                section(7., 9.)
                    .child(
                        div()
                            .flex()
                            .w_full()
                            .gap(px(6.))
                            .child(div().flex_none().mt(px(5.5)).size(px(6.)).rounded_full().bg(t.yellow))
                            .child(div().flex_1().min_w_0().text_size(px(12.)).line_height(px(17.)).text_color(t.text).child(pending.ask.line.clone())),
                    )
                    .when_some(pending.ask.command.clone(), |this, command| this.child(command_box(command, t.text, 11.5, t)))
                    .child(actions)
                    .into_any_element(),
            );
        }
        if let Some(failure) = &task.failure {
            let line = failure.error.clone();
            let detail = card.failed.clone();
            let retry = session.clone();
            let take_over = session.clone();
            let see = session.clone();
            return Some(
                section(7., 9.)
                    .child(
                        div()
                            .flex()
                            .w_full()
                            .gap(px(6.))
                            .child(div().pt(px(2.)).child(Icon::new(IconName::TriangleAlert).size(px(12.)).text_color(t.red)))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(12.))
                                    .line_height(px(17.))
                                    .text_color(t.text)
                                    .child(format!("{} stopped: {line}", failure.who.label())),
                            ),
                    )
                    .when_some(detail, |this, detail| this.child(command_box(detail, t.red.blend(t.veil(0x99)), 11., t)))
                    .child(
                        div()
                            .id("see-what-happened")
                            .control(gpui_kit::accesskit::Role::Button, "See what happened", t)
                            .text_size(px(12.))
                            .text_color(t.blue)
                            .cursor_pointer()
                            .child("See what happened")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.open_task(see.clone(), window, cx)
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(div().flex_1())
                            .child(Btn::new("take-over", "Take over").on_click(cx.listener(move |this, _, window, cx| this.open_in_code(take_over.clone(), window, cx))))
                            .child(Btn::new("retry", "Retry").primary().on_click(cx.listener(move |this, _, _, cx| this.retry(&retry, cx)))),
                    )
                    .into_any_element(),
            );
        }
        // Cut off when dove closed: it waits for your Resume.
        if let Some(cut) = session.read(cx).interruption() {
            let resume = session.clone();
            return Some(
                section(7., 9.)
                    .child(
                        div()
                            .flex()
                            .w_full()
                            .gap(px(6.))
                            .child(div().flex_none().mt(px(5.5)).size(px(6.)).rounded_full().bg(t.yellow))
                            .child(div().flex_1().min_w_0().text_size(px(12.)).line_height(px(17.)).text_color(t.text).child(cut.line())),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(div().flex_1())
                            .child(Btn::new("resume", "Resume").primary().on_click(cx.listener(move |this, _, _, cx| this.retry(&resume, cx)))),
                    )
                    .into_any_element(),
            );
        }
        // Stopped before its end: what it left in the project, and Resume.
        if let Outcome::Stopped { files } = task.outcome {
            let (review, resume) = (session.clone(), session.clone());
            let line = match files {
                0 => "Stopped before it finished".to_string(),
                files => format!("Stopped · {} changed in the project", board::files_label(files)),
            };
            return Some(
                section(7., 9.)
                    .child(
                        div()
                            .flex()
                            .w_full()
                            .items_center()
                            .gap(px(6.))
                            .child(Icon::new(IconName::CircleStop).size(px(13.)).text_color(t.text_secondary))
                            .child(div().flex_1().min_w_0().text_size(px(12.)).line_height(px(17.)).text_color(t.text).child(line)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(div().flex_1())
                            .when(files > 0, |this| {
                                this.child(Btn::new("stopped-review", "Review").on_click(cx.listener(move |this, _, window, cx| this.review(review.clone(), window, cx))))
                            })
                            .child(Btn::new("stopped-resume", "Resume").primary().on_click(cx.listener(move |this, _, _, cx| this.resume_stopped(&resume, cx)))),
                    )
                    .into_any_element(),
            );
        }
        if let Some(compacting) = &card.compacting {
            let what = match compacting.messages {
                0 => format!("Compacting · {} earlier {}", compacting.turns, if compacting.turns == 1 { "turn" } else { "turns" }),
                1 => "Compacting · 1 message".to_string(),
                messages => format!("Compacting · {messages} messages"),
            };
            return Some(
                section(6., 8.)
                    .child(
                        div()
                            .flex()
                            .w_full()
                            .items_center()
                            .gap(px(6.))
                            .child(crate::kit::spinner(13., t.purple))
                            .child(div().text_size(px(12.)).text_color(t.text).child(what))
                            .child(div().flex_1())
                            .when_some(compacting.left, |this, left| {
                                this.child(div().flex_none().text_size(px(11.5)).text_color(t.text_muted).child(board::about(left)))
                            }),
                    )
                    .child(compacting_bar(card.id, compacting.done, t, cx))
                    .into_any_element(),
            );
        }
        // Paused on its provider, it can't compact either: 89667's paused
        // cards drop the warning.
        if task.context >= board::almost_full() && task.column == Column::Working && card.stall.is_none() {
            let open = matches!(&self.popup, Some(Popup::Compact { session, .. }) if session.entity_id() == card.id);
            return Some(
                div()
                    .flex()
                    .w_full()
                    .items_center()
                    .gap(px(6.))
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(t.veil(0x12))
                    .child(Icon::new(IconName::TriangleAlert).size(px(12.)).text_color(t.yellow))
                    .child(div().text_size(px(12.)).text_color(t.yellow).child("Context almost full"))
                    .child(div().flex_1())
                    .child(Btn::new("compact", "Compact").when(open, Btn::soft).on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                        this.popup = Some(Popup::Compact { session: session.clone(), anchor: event.position() });
                        cx.notify();
                    })))
                    .into_any_element(),
            );
        }
        None
    }

    /// Ready to review: its files and lines, Review, and its tests. A task
    /// on a branch of its own counts what its branch changed, and offers to
    /// merge it into the branch it started from.
    fn render_ready(&self, card: &Card, t: &Tokens, cx: &mut Context<Self>) -> Div {
        let task = &card.task;
        let session = task.session.clone();
        let branch = crate::tasks::branch::unmerged(&session, cx);
        let (files, added, removed) = branch.as_ref().map_or((task.files, task.added, task.removed), |branch| (branch.files, branch.added, branch.removed));
        let merge = session.clone();
        // Untracked files of the project too many or too large to copy in
        // when it started: say so where Merge is offered.
        let left_out = branch.as_ref().and_then(|branch| branch.left_out);
        div()
            .flex()
            .flex_col()
            .w_full()
            .gap(px(6.))
            .child(
                // The buttons go under the counts when the card is too
                // narrow for both on one line.
                div()
                    .flex()
                    .flex_wrap()
                    .w_full()
                    .items_center()
                    .gap_x(px(8.))
                    .gap_y(px(6.))
                    .text_size(px(12.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(div().text_color(t.text_secondary).child(board::files_label(files)))
                            .child(div().text_color(t.green).child(format!("+{added}")))
                            .child(div().text_color(t.red).child(format!("−{removed}"))),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .justify_end()
                            .ml_auto()
                            .items_center()
                            .gap(px(8.))
                            .child(Btn::new("review", "Review").on_click(cx.listener(move |this, _, window, cx| this.review(session.clone(), window, cx))))
                            .when_some(branch, |this, branch| {
                                this.child(
                                    Btn::new("merge", format!("Merge into {}", branch.base))
                                        .primary()
                                        .on_click(cx.listener(move |this, _, window, cx| this.merge_branch(&merge, window, cx))),
                                )
                            }),
                    ),
            )
            .when_some(left_out, |this, left_out| this.child(div().text_size(px(11.5)).line_height(px(16.)).text_color(t.text_muted).child(left_out.to_string())))
            .when_some(card.tests, |this, (passed, failed)| {
                let (icon, color, line) = if failed > 0 {
                    (IconName::CircleX, t.red, format!("{failed} {} fail", if failed == 1 { "test" } else { "tests" }))
                } else {
                    (IconName::CircleCheck, t.green, format!("{passed} {} pass", if passed == 1 { "test" } else { "tests" }))
                };
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .child(Icon::new(icon).size(px(12.)).text_color(color))
                        .child(div().text_size(px(12.)).text_color(t.text_muted).child(line)),
                )
            })
    }

    /// A done task: what it came to, which agents did it, how long ago.
    pub(super) fn render_done(&self, card: &Card, grouped: bool, cx: &mut Context<Self>) -> AnyElement {
        let t = crate::theme::tokens(cx);
        let id = card.id;
        let session = card.task.session.clone();
        let hovered = self.hovered == Some(id);
        let mark = self.mark(card);
        let mut roles: Vec<Role> = Vec::new();
        for agent in &card.task.agents {
            if !roles.contains(&agent.role) {
                roles.push(agent.role);
            }
        }
        if card.task.outcome == Outcome::Answered || roles.is_empty() {
            roles = vec![Role::Ai];
        }
        let age_text = board::done_age(std::time::SystemTime::now().duration_since(card.finished).unwrap_or_default(), card.day, grouped);
        let menu = session.clone();
        div()
            .id(("done-card", id.as_u64()))
            .role(gpui_kit::accesskit::Role::Button)
            .aria_label(format!("Task: {}, done", card.task.title))
            .flex()
            .flex_none()
            .w_full()
            .gap(px(8.))
            .py(px(8.))
            .px(px(10.))
            .rounded(px(8.))
            .cursor_pointer()
            .map(|this| match mark {
                Mark::Open => this.bg(with_alpha(t.blue, 0x12)).border(px(1.5)).border_color(t.blue),
                Mark::Selected => this.border(px(1.5)).border_color(t.blue),
                Mark::Hovered => this.bg(t.veil(0x08)).border_1().border_color(t.veil(0x1a)),
                _ => this.border_1().border_color(t.veil(0x0f)),
            })
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    this.hovered = Some(id);
                } else if this.hovered == Some(id) {
                    this.hovered = None;
                }
                cx.notify();
            }))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| this.open_task(session.clone(), window, cx)))
            .map(|this| match card.task.outcome {
                Outcome::Stopped { .. } => this.child(Icon::new(IconName::CircleStop).size(px(14.)).text_color(t.text_secondary)),
                _ => this.child(Icon::new(IconName::Check).size(px(14.)).text_color(t.green)),
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(px(3.))
                    .child(div().text_size(px(12.5)).line_height(px(17.)).text_color(t.text_secondary).child(card.task.title.clone()))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .children(roles.into_iter().map(|role| role_icon(role, if role == Role::Worker || role == Role::Ai { 13. } else { 15. }, &t)))
                            .child(div().text_size(px(11.5)).text_color(t.text_muted).child(card.task.outcome.label()))
                            .when(matches!(card.task.outcome, Outcome::Stopped { .. }), |this| {
                                let resume = card.task.session.clone();
                                this.child(
                                    div()
                                        .id(("done-card-resume", id.as_u64()))
                                        .control(gpui_kit::accesskit::Role::Button, "Resume", &t)
                                        .text_size(px(11.5))
                                        .text_color(t.blue)
                                        .cursor_pointer()
                                        .hover(|this| this.underline())
                                        .child("Resume")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.resume_stopped(&resume, cx);
                                        })),
                                )
                            }),
                    )
                    // Servers it left running, for the user to open (#301).
                    .children(crate::servers::card_line(&card.task.session, cx)),
            )
            .child(if hovered {
                more_button(
                    id,
                    matches!(self.popup, Some(Popup::DoneMenu { ref session, .. }) if session.entity_id() == id),
                    &t,
                    cx.listener(move |this, event: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        this.popup = Some(Popup::DoneMenu { session: menu.clone(), anchor: event.position() });
                        cx.notify();
                    }),
                )
                .into_any_element()
            } else {
                age(age_text, t.text_faint).into_any_element()
            })
            .into_any_element()
    }

    /// A task that ran before (its chat in `dove.db`, no open task showing
    /// it): drawn as a done card, or (one dove's closing cut off, in Needs
    /// you) with its line and Resume; a click, or ⋯, reopens it first.
    pub(super) fn render_past(&self, past: &Past, day: Day, grouped: bool, cx: &mut Context<Self>) -> AnyElement {
        let t = crate::theme::tokens(cx);
        let id = past.id.clone();
        let hovered = self.hovered_past.as_ref() == Some(&id);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64;
        let elapsed = std::time::Duration::from_millis(u64::try_from(now - past.updated_at).unwrap_or(0));
        let open = past.clone();
        let menu = past.clone();
        let hover = id.clone();
        let resume = past.interrupted.is_some().then(|| past.clone());
        div()
            .id(SharedString::from(format!("past-{id}")))
            .role(gpui_kit::accesskit::Role::Button)
            .aria_label(format!("Task: {}, {}", past.title, past.label()))
            .flex()
            .flex_none()
            .w_full()
            .gap(px(8.))
            .py(px(8.))
            .px(px(10.))
            .rounded(px(8.))
            .cursor_pointer()
            .map(|this| if hovered { this.bg(t.veil(0x08)).border_1().border_color(t.veil(0x1a)) } else { this.border_1().border_color(t.veil(0x0f)) })
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    this.hovered_past = Some(hover.clone());
                } else if this.hovered_past.as_ref() == Some(&hover) {
                    this.hovered_past = None;
                }
                cx.notify();
            }))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                if let Some(session) = this.reopen(&open, window, cx) {
                    this.open_task(session, window, cx);
                }
            }))
            .child(if past.interrupted.is_some() {
                Icon::new(IconName::Pause).size(px(14.)).text_color(t.warning)
            } else {
                Icon::new(IconName::Check).size(px(14.)).text_color(t.green)
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(px(3.))
                    .child(div().text_size(px(12.5)).line_height(px(17.)).text_color(t.text_secondary).child(past.title.clone()))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .children(past.roles.iter().map(|role| role_icon(*role, if matches!(role, Role::Worker | Role::Ai) { 13. } else { 15. }, &t)))
                            // The whole line, wrapped: what was cut off.
                            .child(div().flex_1().min_w_0().text_size(px(11.5)).line_height(px(15.)).text_color(t.text_muted).child(past.label())),
                    )
                    .when_some(resume, |this, resume| {
                        this.child(div().flex().pt(px(3.)).child(div().flex_1()).child(
                            Btn::new("past-resume", "Resume").primary().on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.resume_past(&resume, window, cx);
                            })),
                        ))
                    }),
            )
            .child(if hovered {
                div()
                    .id(SharedString::from(format!("past-more-{id}")))
                    .control(gpui_kit::accesskit::Role::Button, "More", &t)
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .w(px(22.))
                    .h(px(20.))
                    .rounded(px(5.))
                    .bg(t.veil(0x14))
                    .hover(|this| this.bg(t.veil(0x29)))
                    .child(Icon::new(IconName::Ellipsis).size(px(15.)).text_color(t.text_secondary))
                    .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        this.popup = Some(Popup::PastMenu { past: menu.clone(), anchor: event.position() });
                        cx.notify();
                    }))
                    .into_any_element()
            } else {
                age(board::done_age(elapsed, day, grouped), t.text_faint).into_any_element()
            })
            .into_any_element()
    }

    /// Retry a failed task: it goes on from where it stopped, as Tasks at
    /// once allows.
    pub(super) fn retry(&mut self, session: &Entity<crate::agents::AgentSession>, cx: &mut Context<Self>) {
        if session.read(cx).interruption().is_some() {
            crate::ai::queue::resume_or_wait(session, cx);
        } else {
            crate::ai::queue::send_or_wait(session, "That failed. Look at what went wrong and try again.".into(), Vec::new(), cx);
        }
        cx.notify();
    }

    /// Resume a stopped task: its lead goes on where it was stopped, and
    /// sets its agents going again with what they had saved, as Tasks at
    /// once allows.
    pub(super) fn resume_stopped(&mut self, session: &Entity<crate::agents::AgentSession>, cx: &mut Context<Self>) {
        crate::ai::queue::send_or_wait(session, crate::tasks::GO_ON.into(), Vec::new(), cx);
        cx.notify();
    }
}

/// The plan's steps, "2 of 4", and how full the context is.
fn render_foot(card: &Card, t: &Tokens) -> Div {
    let task = &card.task;
    let (done, all) = task.progress();
    let full = task.context >= board::almost_full();
    let color = if full { t.yellow } else { t.text };
    div()
        .flex()
        .w_full()
        .items_center()
        .gap(px(8.))
        .when(all > 0, |this| {
            // A failed task's step in progress is where it stopped.
            let states: Vec<StepState> = task
                .steps
                .iter()
                .map(|step| match step {
                    StepState::Active | StepState::Needs if task.failure.is_some() => StepState::Failed,
                    step => *step,
                })
                .collect();
            this.child(steps(&states, 18., t))
                .child(div().text_size(px(11.5)).text_color(t.text_muted).child(format!("{done} of {all}")))
        })
        .child(div().flex_1())
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(4.))
                .child(ring(12., 1.75, task.context, color, t))
                .child(div().text_size(px(11.5)).text_color(if full { t.yellow } else { t.text_muted }).child(board::percent(task.context))),
        )
}

/// A card's age, at the top right.
fn age(text: String, color: Hsla) -> Div {
    div().flex_none().text_size(px(11.5)).text_color(color).child(text)
}

/// The ⋯ of a hovered card.
fn more_button(id: EntityId, open: bool, t: &Tokens, on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Stateful<Div> {
    div()
        .id(("more", id.as_u64()))
        .control(gpui_kit::accesskit::Role::Button, "More", t)
        .aria_expanded(open)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .w(px(22.))
        .h(px(20.))
        .rounded(px(5.))
        .bg(t.veil(if open { 0x29 } else { 0x14 }))
        .hover(|this| this.bg(t.veil(0x29)))
        .child(Icon::new(IconName::Ellipsis).size(px(15.)).text_color(t.text_secondary))
        .on_click(on_click)
}

/// A command, or an error's text, in mono on a dark well.
fn command_box(text: impl Into<SharedString>, color: Hsla, size: f32, t: &Tokens) -> Div {
    div()
        .w_full()
        .py(px(5.))
        .px(px(8.))
        .rounded(px(6.))
        .bg(with_alpha(t.well_bg, 0x40))
        .font_family(t.mono_font.clone())
        .text_size(px(size))
        .line_height(px(15.))
        .text_color(color)
        .child(text.into())
}

/// Compacting's bar: how far the notes are; a sweep while the model still
/// reads the conversation and has written nothing yet.
fn compacting_bar(id: EntityId, done: Option<f32>, t: &Tokens, cx: &App) -> AnyElement {
    let track = div().relative().w_full().h(px(4.)).rounded(px(2.)).bg(t.veil(0x1a)).overflow_hidden();
    if let Some(done) = done {
        return track.child(div().absolute().top_0().bottom_0().left_0().w(relative(done)).rounded(px(2.)).bg(t.purple)).into_any_element();
    }
    let fill = div().absolute().top_0().bottom_0().w(relative(0.4)).rounded(px(2.)).bg(t.purple);
    let pulse = crate::motion::duration(std::time::Duration::from_millis(1600), cx);
    let fill = if pulse.is_zero() {
        fill.left_0().into_any_element()
    } else {
        fill.with_animation(("compacting", id.as_u64()), Animation::new(pulse).repeat(), |fill, delta| fill.left(relative(delta * 0.6)))
            .into_any_element()
    };
    track.child(fill).into_any_element()
}
