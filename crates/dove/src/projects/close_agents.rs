//! "3 agents are working in dove" (147295's "Closing a project while agents
//! work"): closing the window, or its last project, while agents work asks
//! once what to do with them: keep them working (Dove stays in the tray, or
//! the Dock on a Mac),
//! pause them (they go on when the project opens again) or stop them (what
//! they did stays to review). Quitting asks once for every window, naming
//! each project with its agents. "Don't ask again" keeps the answer in
//! Settings › Projects › Closing a window. It answers keys as a confirm
//! does: Enter takes the close, Esc cancels, Tab and the arrows move the
//! choice.

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
#[cfg(automation)]
use serde_json::{Value, json};

use super::ui;
use crate::chrome::confirm::{self, Accept, Dismiss, NextChoice, PreviousChoice};
use crate::settings::store::{self, Scope};
use crate::theme::{tokens, with_alpha};

/// The setting that holds a remembered answer ("ask" until one is).
pub const SETTING: &str = "projects.close_agents";

/// What happens to the agents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnClose {
    Keep,
    Pause,
    Stop,
}

impl OnClose {
    pub fn id(self) -> &'static str {
        match self {
            OnClose::Keep => "keep",
            OnClose::Pause => "pause",
            OnClose::Stop => "stop",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        [OnClose::Keep, OnClose::Pause, OnClose::Stop].into_iter().find(|choice| choice.id() == id)
    }

    /// The answer kept by "Don't ask again", if any.
    pub fn remembered() -> Option<Self> {
        Self::from_id(&store::get::<String>(SETTING, None))
    }

    fn label(self) -> &'static str {
        match self {
            OnClose::Keep => "Keep them working",
            OnClose::Pause => "Pause them",
            OnClose::Stop => "Stop them",
        }
    }
}

/// What is being closed: the window, (another window still open) its last
/// project, or Dove with every window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Closing {
    Window,
    Project,
    Quit,
}

/// The agents at work in one project, as the question names them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Working {
    /// The project ("dove").
    pub name: String,
    /// Agents at work in the project's folder.
    pub in_folder: usize,
    /// Agents at work on a task's own branch (its worktree)…
    pub on_branch: usize,
    /// …in this many tasks.
    pub branch_tasks: usize,
}

impl Working {
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into(), ..Self::default() }
    }

    /// A task with `agents` at work, on a branch of its own or in the
    /// project's folder.
    pub fn add(&mut self, agents: usize, own_branch: bool) {
        if own_branch {
            self.on_branch += agents;
            self.branch_tasks += 1;
        } else {
            self.in_folder += agents;
        }
    }

    pub fn count(&self) -> usize {
        self.in_folder + self.on_branch
    }

    /// Where their work is: "in the project folder", "on its task's own
    /// branch", or both with how many agents work where.
    pub fn place(&self) -> String {
        let branch = match (self.on_branch, self.branch_tasks) {
            (1, _) => "on its task's own branch",
            (_, 1) => "on their task's own branch",
            _ => "on their tasks' own branches",
        };
        match (self.in_folder, self.on_branch) {
            (_, 0) => "in the project folder".into(),
            (0, _) => branch.into(),
            (folder, on_branch) => format!("{folder} in the project folder, {on_branch} {branch}"),
        }
    }
}

/// "1 agent", "3 agents".
fn agents(count: usize) -> String {
    match count {
        1 => "1 agent".into(),
        n => format!("{n} agents"),
    }
}

fn total(projects: &[Working]) -> usize {
    projects.iter().map(Working::count).sum()
}

/// "3 agents are working in dove", or over several projects "4 agents are
/// working in 2 projects".
pub fn title(projects: &[Working]) -> String {
    let count = total(projects);
    let verb = if count == 1 { "is" } else { "are" };
    match projects {
        [one] => format!("{} {verb} working in {}", agents(count), one.name),
        _ => format!("{} {verb} working in {} projects", agents(count), projects.len()),
    }
}

/// What the close does to the agents and where their work stays.
pub fn lead(closing: Closing, projects: &[Working]) -> String {
    let (them, their) = if total(projects) == 1 { ("it", "Its") } else { ("them", "Their") };
    let one = match projects {
        [one] => Some(one),
        _ => None,
    };
    match (closing, one) {
        (Closing::Quit, Some(one)) => format!("Quitting dove stops {them}. {their} work so far stays {}.", one.place()),
        (Closing::Quit, None) => format!("Quitting dove stops {them}. {their} work so far stays where it is:"),
        (Closing::Window, Some(one)) => format!("Closing {}'s window doesn't have to stop {them}. {their} work stays {} either way.", one.name, one.place()),
        (Closing::Window, None) => format!("Closing this window doesn't have to stop {them}. {their} work stays where it is either way:"),
        (Closing::Project, Some(one)) => format!("Closing {} doesn't have to stop {them}. {their} work stays {} either way.", one.name, one.place()),
        (Closing::Project, None) => format!("Closing it doesn't have to stop {them}. {their} work stays where it is either way:"),
    }
}

/// Over several projects, one line each: "chip8-emu: 3 agents, in the
/// project folder". None for one project ([`lead`] names it).
pub fn rows(projects: &[Working]) -> Vec<String> {
    if projects.len() < 2 {
        return Vec::new();
    }
    projects.iter().map(|project| format!("{}: {}, {}", project.name, agents(project.count()), project.place())).collect()
}

/// What `choice` does, said under it.
pub fn detail(choice: OnClose, closing: Closing, projects: &[Working], in_dock: bool) -> String {
    let open = match projects {
        [one] => one.name.clone(),
        _ => "their project".into(),
    };
    match (choice, closing) {
        (OnClose::Keep, Closing::Window) if in_dock => "Dove stays in the Dock and tells you when they need you".into(),
        (OnClose::Keep, Closing::Window) => "Dove stays in the tray and tells you when they need you".into(),
        (OnClose::Keep, _) => "Dove tells you when they need you".into(),
        // Dove gone, the next start finds them cut off: they wait in Needs
        // you until Resume.
        (OnClose::Pause, Closing::Quit) => format!("They wait in Needs you with Resume when you open {open}"),
        (OnClose::Pause, _) => format!("They pick up where they left off when you open {open}"),
        (OnClose::Stop, _) => "What they've done so far is kept to review".into(),
    }
}

/// The button that closes: "Quit dove", "Close dove", "Close window".
pub fn button(closing: Closing, projects: &[Working]) -> String {
    match (closing, projects) {
        (Closing::Quit, _) => "Quit dove".into(),
        (_, [one]) => format!("Close {}", one.name),
        (Closing::Window, _) => "Close window".into(),
        (Closing::Project, _) => "Close project".into(),
    }
}

/// "2 tasks waiting for a slot will wait again when you open markov-gen",
/// over several projects "5 tasks waiting for a slot will wait again when
/// you open budget-web (1), markov-gen (2) and todo-api (2)": the tasks
/// Settings › Agents › Tasks at once holds, by project. Without Resume
/// interrupted tasks (`resumes`) they come back waiting for you: "…will
/// wait in Needs you when you open …". None when none waits.
pub fn waiting_line(waiting: &[(String, usize)], resumes: bool) -> Option<String> {
    let count: usize = waiting.iter().map(|(_, count)| count).sum();
    let tasks = if count == 1 { "1 task".to_string() } else { format!("{count} tasks") };
    let projects = match waiting {
        [] => return None,
        [(name, _)] => name.clone(),
        [first @ .., (last, last_count)] => {
            let first: Vec<String> = first.iter().map(|(name, count)| format!("{name} ({count})")).collect();
            format!("{} and {last} ({last_count})", first.join(", "))
        }
    };
    let wait = if resumes { "wait again" } else { "wait in Needs you" };
    Some(format!("{tasks} waiting for a slot will {wait} when you open {projects}."))
}

pub enum CloseAgentsEvent {
    Cancel,
    Close(OnClose),
}

pub struct CloseAgentsDialog {
    /// The projects the agents work in, with how many work where.
    projects: Vec<Working>,
    /// A quit's: the tasks waiting for a free slot, by project, and whether
    /// they start by themselves when back (Resume interrupted tasks).
    waiting: Vec<(String, usize)>,
    resumes: bool,
    closing: Closing,
    /// Dove can stay in the tray (or the Dock) here.
    keep_possible: bool,
    choice: OnClose,
    remember: bool,
    focus: FocusHandle,
    /// Where each button and choice was last drawn, by id, for `state`.
    drawn: Rc<RefCell<HashMap<SharedString, Bounds<Pixels>>>>,
}

impl EventEmitter<CloseAgentsEvent> for CloseAgentsDialog {}

impl Focusable for CloseAgentsDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl CloseAgentsDialog {
    pub fn new(projects: Vec<Working>, closing: Closing, keep_possible: bool, cx: &mut Context<Self>) -> Self {
        Self {
            projects,
            waiting: Vec::new(),
            resumes: false,
            closing,
            keep_possible,
            choice: if keep_possible { OnClose::Keep } else { OnClose::Pause },
            remember: false,
            focus: cx.focus_handle(),
            drawn: Rc::default(),
        }
    }

    /// Name the tasks waiting for a free slot (a quit's), by project;
    /// `resumes`: they start by themselves when back.
    pub fn with_waiting(mut self, waiting: Vec<(String, usize)>, resumes: bool) -> Self {
        self.waiting = waiting;
        self.resumes = resumes;
        self
    }

    fn choices(&self) -> Vec<OnClose> {
        [OnClose::Keep, OnClose::Pause, OnClose::Stop].into_iter().filter(|choice| *choice != OnClose::Keep || self.keep_possible).collect()
    }

    /// Move the choice `by` places round.
    fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        let choices = self.choices();
        let at = choices.iter().position(|choice| *choice == self.choice).unwrap_or(0);
        self.choice = choices[(at as isize + by).rem_euclid(choices.len() as isize) as usize];
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if self.remember {
            store::set(SETTING, &Scope::User, Some(serde_json::json!(self.choice.id())), cx);
        }
        cx.emit(CloseAgentsEvent::Close(self.choice));
    }

    fn detail(&self, choice: OnClose) -> String {
        detail(choice, self.closing, &self.projects, dove_os::tray::lives_in_dock())
    }

    /// What the dialog says under its title, a line each: what the close
    /// does, the projects, the tasks waiting for a slot.
    fn said(&self) -> String {
        let mut said = vec![lead(self.closing, &self.projects)];
        said.extend(rows(&self.projects));
        said.extend(waiting_line(&self.waiting, self.resumes));
        said.join("\n")
    }

    /// Keep where `element` (id `id`) is drawn, for `state`.
    fn measured(&self, id: &'static str, element: Stateful<Div>) -> Stateful<Div> {
        let drawn = self.drawn.clone();
        element.relative().child(
            canvas(
                move |bounds, _, _| {
                    drawn.borrow_mut().insert(id.into(), bounds);
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_full(),
        )
    }

    /// The question, its choices and buttons, for the automation's `state`
    /// (as a confirm's, with the choices and "Don't ask again" too).
    #[cfg(automation)]
    pub fn automation_state(&self) -> Value {
        let drawn = self.drawn.borrow();
        let at = |id: &str, mut value: Value| {
            if let Some(bounds) = drawn.get(id) {
                value["x"] = json!(f32::from(bounds.origin.x));
                value["y"] = json!(f32::from(bounds.origin.y));
                value["width"] = json!(f32::from(bounds.size.width));
                value["height"] = json!(f32::from(bounds.size.height));
            }
            value
        };
        let choices: Vec<Value> = self
            .choices()
            .into_iter()
            .map(|choice| at(choice_id(choice), json!({ "label": choice.label(), "detail": self.detail(choice), "picked": choice == self.choice })))
            .collect();
        json!({
            "title": title(&self.projects),
            "detail": self.said(),
            "buttons": [
                at("close-agents-cancel", json!({ "label": "Cancel", "default": false, "cancel": true, "danger": false })),
                at("close-agents-close", json!({ "label": button(self.closing, &self.projects), "default": true, "cancel": false, "danger": false })),
            ],
            "choices": choices,
            "remember": at("close-agents-remember", json!({ "label": "Don't ask again", "checked": self.remember })),
        })
    }
}

fn choice_id(choice: OnClose) -> &'static str {
    match choice {
        OnClose::Keep => "close-agents-keep",
        OnClose::Pause => "close-agents-pause",
        OnClose::Stop => "close-agents-stop",
    }
}

impl Render for CloseAgentsDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = tokens(cx);
        let this = cx.entity().downgrade();
        let group = div().id("close-agents-choices").role(accesskit::Role::RadioGroup).aria_label("What happens to the agents").flex().flex_col().gap(px(6.));
        let options = self.choices().into_iter().fold(group, |column, choice| {
            let on = self.choice == choice;
            let option = div()
                .id(choice_id(choice))
                // Focus stays on the card, where Tab and the arrows move the
                // choice: the picked one is what a screen reader says is
                // focused.
                .role(accesskit::Role::RadioButton)
                .aria_label(choice.label())
                .aria_description(self.detail(choice))
                .aria_toggled(accesskit::Toggled::from(on))
                .when(on, |this| this.aria_active_descendant())
                .flex()
                .items_center()
                .gap(px(10.))
                .py(px(9.))
                .px(px(11.))
                .rounded(px(8.))
                .cursor_pointer()
                .map(|this| if on { this.bg(with_alpha(t.blue, 0x14)).border(px(1.5)).border_color(t.blue) } else { this.border_1().border_color(t.veil(0x1a)).hover(|this| this.bg(t.veil(0x08))) })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.choice = choice;
                    cx.notify();
                }))
                .child(div().flex_none().size(px(16.)).rounded_full().map(|this| if on { this.border(px(4.5)).border_color(t.blue) } else { this.border_1().border_color(t.veil(0x4d)) }))
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(div().text_size(px(12.5)).line_height(px(15.)).font_weight(FontWeight::MEDIUM).text_color(t.text).child(choice.label()))
                        .child(div().text_size(px(11.5)).line_height(px(16.)).text_color(t.text_muted).child(self.detail(choice))),
                );
            column.child(self.measured(choice_id(choice), option))
        });
        let rows = rows(&self.projects);
        let remember = self.remember;
        let line = |text: String| div().text_size(px(12.5)).line_height(px(19.)).text_color(t.text_secondary).child(text);
        let close = button(self.closing, &self.projects);
        ui::card("close-agents", 500., &t)
            .role(accesskit::Role::AlertDialog)
            .aria_label(title(&self.projects))
            .aria_description(self.said())
            .key_context(confirm::CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &Accept, _, cx| this.close(cx)))
            .on_action(cx.listener(|_, _: &Dismiss, _, cx| cx.emit(CloseAgentsEvent::Cancel)))
            .on_action(cx.listener(|this, _: &NextChoice, _, cx| this.step(1, cx)))
            .on_action(cx.listener(|this, _: &PreviousChoice, _, cx| this.step(-1, cx)))
            .child(ui::head(
                None,
                title(&self.projects),
                move |_, cx| {
                    let _ = this.update(cx, |_, cx| cx.emit(CloseAgentsEvent::Cancel));
                },
                &t,
            ))
            .child(
                ui::body()
                    .child(line(lead(self.closing, &self.projects)))
                    .when(!rows.is_empty(), |body| body.child(rows.into_iter().fold(div().flex().flex_col().pl(px(10.)), |list, row| list.child(line(format!("· {row}"))))))
                    .when_some(waiting_line(&self.waiting, self.resumes), |body, waiting| body.child(line(waiting)))
                    .child(options),
            )
            .child(
                ui::foot(&t)
                    .child(self.measured(
                        "close-agents-remember",
                        div()
                            .id("close-agents-remember")
                            .role(accesskit::Role::CheckBox)
                            .aria_label("Don't ask again")
                            .aria_toggled(accesskit::Toggled::from(remember))
                            .flex()
                            .items_center()
                            .gap(px(7.))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remember = !remember;
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .flex()
                                    .flex_none()
                                    .items_center()
                                    .justify_center()
                                    .size(px(14.))
                                    .rounded(px(4.))
                                    .map(|this| if remember { this.bg(t.blue) } else { this.border_1().border_color(t.veil(0x4d)) })
                                    .when(remember, |this| this.child(Icon::new(IconName::Check).size(px(10.)).text_color(gpui_kit::white()))),
                            )
                            .child(div().text_size(px(12.)).line_height(px(15.)).text_color(t.text_secondary).child("Don't ask again")),
                    ))
                    .child(div().flex_1())
                    .child(self.measured(
                        "close-agents-cancel",
                        ui::outline_btn("close-agents-cancel", "Cancel", None, &t)
                            .role(accesskit::Role::Button)
                            .aria_label("Cancel")
                            .aria_keyshortcuts("Escape")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(CloseAgentsEvent::Cancel))),
                    ))
                    .child(self.measured(
                        "close-agents-close",
                        ui::light_btn("close-agents-close", close.clone(), None, &t)
                            .role(accesskit::Role::Button)
                            .aria_label(close)
                            .aria_keyshortcuts("Enter")
                            .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                    )),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::prelude::rust_2024::test;

    fn project(name: &str, tasks: &[(usize, bool)]) -> Working {
        let mut working = Working::new(name);
        for (agents, own_branch) in tasks {
            working.add(*agents, *own_branch);
        }
        working
    }

    #[test]
    fn answers_round_trip() {
        for choice in [OnClose::Keep, OnClose::Pause, OnClose::Stop] {
            assert_eq!(OnClose::from_id(choice.id()), Some(choice));
        }
        assert_eq!(OnClose::from_id("ask"), None);
    }

    #[test]
    fn the_title_counts_one_project_or_names_how_many() {
        assert_eq!(title(&[project("dove", &[(3, false)])]), "3 agents are working in dove");
        assert_eq!(title(&[project("blog", &[(1, false)])]), "1 agent is working in blog");
        let both = [project("minecraft-clone", &[(1, false)]), project("chip8-emu", &[(3, false)])];
        assert_eq!(title(&both), "4 agents are working in 2 projects");
    }

    #[test]
    fn the_work_is_where_the_agents_work() {
        assert_eq!(project("a", &[(2, false)]).place(), "in the project folder");
        assert_eq!(project("a", &[(1, true)]).place(), "on its task's own branch");
        assert_eq!(project("a", &[(3, true)]).place(), "on their task's own branch");
        assert_eq!(project("a", &[(1, true), (1, true)]).place(), "on their tasks' own branches");
        assert_eq!(project("a", &[(2, false), (1, true)]).place(), "2 in the project folder, 1 on its task's own branch");
    }

    #[test]
    fn quitting_names_each_project_with_its_own_count() {
        let both = [project("minecraft-clone", &[(1, false)]), project("chip8-emu", &[(3, false)])];
        assert_eq!(lead(Closing::Quit, &both), "Quitting dove stops them. Their work so far stays where it is:");
        assert_eq!(rows(&both), ["minecraft-clone: 1 agent, in the project folder", "chip8-emu: 3 agents, in the project folder"]);
        assert_eq!(button(Closing::Quit, &both), "Quit dove");
        assert_eq!(detail(OnClose::Pause, Closing::Quit, &both, false), "They wait in Needs you with Resume when you open their project");
        let one = [project("wasm-interp", &[(1, false)])];
        assert_eq!(lead(Closing::Quit, &one), "Quitting dove stops it. Its work so far stays in the project folder.");
        assert!(rows(&one).is_empty(), "the lead names the one project");
        assert_eq!(button(Closing::Quit, &one), "Quit dove", "quitting never says Close");
        assert_eq!(detail(OnClose::Pause, Closing::Quit, &one, false), "They wait in Needs you with Resume when you open wasm-interp");
    }

    #[test]
    fn closing_a_window_or_project_says_close() {
        let one = [project("dove", &[(2, false)])];
        assert_eq!(lead(Closing::Window, &one), "Closing dove's window doesn't have to stop them. Their work stays in the project folder either way.");
        assert_eq!(button(Closing::Window, &one), "Close dove");
        assert_eq!(button(Closing::Project, &one), "Close dove");
        assert_eq!(detail(OnClose::Pause, Closing::Window, &one, false), "They pick up where they left off when you open dove");
        let both = [project("dove", &[(1, true)]), project("blog", &[(1, false)])];
        assert_eq!(button(Closing::Window, &both), "Close window", "not named after one of the window's projects");
        assert_eq!(rows(&both), ["dove: 1 agent, on its task's own branch", "blog: 1 agent, in the project folder"]);
    }

    #[test]
    fn a_quit_says_the_tasks_waiting_for_a_slot_will_wait_again_by_project() {
        let named = |waiting: &[(&str, usize)]| waiting_line(&waiting.iter().map(|(name, count)| (name.to_string(), *count)).collect::<Vec<_>>(), true);
        assert_eq!(named(&[]), None);
        assert_eq!(named(&[("markov-gen", 1)]).as_deref(), Some("1 task waiting for a slot will wait again when you open markov-gen."));
        assert_eq!(named(&[("markov-gen", 2)]).as_deref(), Some("2 tasks waiting for a slot will wait again when you open markov-gen."));
        assert_eq!(
            named(&[("budget-web", 1), ("markov-gen", 2), ("todo-api", 2)]).as_deref(),
            Some("5 tasks waiting for a slot will wait again when you open budget-web (1), markov-gen (2) and todo-api (2).")
        );
        assert_eq!(named(&[("budget-web", 1), ("todo-api", 1)]).as_deref(), Some("2 tasks waiting for a slot will wait again when you open budget-web (1) and todo-api (1)."));
        // Resume interrupted tasks off: they come back waiting for you.
        assert_eq!(
            waiting_line(&[("markov-gen".to_string(), 2)], false).as_deref(),
            Some("2 tasks waiting for a slot will wait in Needs you when you open markov-gen.")
        );
    }
}

#[cfg(test)]
mod key_tests {
    use super::*;
    use gpui_test::VisualTestContext;
    use std::{cell::RefCell, prelude::rust_2024::test, rc::Rc};

    /// The answers the dialog gave for `keys`, pressed with it shown.
    fn answers(keys: &str) -> Vec<Option<OnClose>> {
        let cx = gpui_test::TestAppContext::single();
        let mut dialog = None;
        let window = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(crate::theme::ThemeId::ALL[0], cx);
            confirm::init(cx);
            cx.open_window(WindowOptions::default(), |window, cx| {
                let view = cx.new(|cx| CloseAgentsDialog::new(vec![Working { name: "dove".into(), in_folder: 1, ..Working::default() }], Closing::Quit, false, cx));
                view.read(cx).focus.clone().focus(window, cx);
                dialog = Some(view.clone());
                view
            })
            .expect("the test platform opens windows")
        });
        let dialog = dialog.expect("the window was built");
        let said: Rc<RefCell<Vec<Option<OnClose>>>> = Rc::default();
        let _events = cx.update(|cx| {
            let said = said.clone();
            cx.subscribe(&dialog, move |_, event: &CloseAgentsEvent, _| {
                said.borrow_mut().push(match event {
                    CloseAgentsEvent::Close(answer) => Some(*answer),
                    CloseAgentsEvent::Cancel => None,
                })
            })
        });
        let mut cx = VisualTestContext::from_window(window.into(), &cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes(keys);
        said.take()
    }

    #[test]
    fn enter_takes_the_default_and_escape_cancels() {
        assert_eq!(answers("enter"), [Some(OnClose::Pause)], "Enter quits, pausing them");
        assert_eq!(answers("tab enter"), [Some(OnClose::Stop)], "Tab moves the choice");
        assert_eq!(answers("escape"), [None]);
    }
}
