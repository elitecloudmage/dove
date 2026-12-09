//! The Run view's sidebar: the Run and Debug buttons (and the Run menu of
//! every way to start the project), the session that runs, the project's
//! tasks, its tests as a tree with their results, and what runs in the
//! background.

use std::collections::HashSet;

use dove_build::Job;
use dove_tests::tree::{self, GroupKey, ProjectView, Row, State, StatusFilter, Summary, View};
use gpui_kit::assets::IconName;
use gpui_kit::component::{Icon, h_flex, tooltip::{ManagedTooltipExt as _, Tooltip}, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{
    BottomTab, OutputSource, RunPage, TestFilter, listen,
    background::{self, Process},
    program::{self, Phase as ProgramPhase},
};
use crate::{
    kit::{Btn, Control as _, MenuItem, Role, role_icon, skeleton, spinner},
    panes::{
        build,
        debug::{
            self as debugger,
            store::{Phase as DebugPhase, Status},
        },
        tests::{self as tests_pane, store::Request},
    },
    theme::{Tokens, tokens, with_alpha},
};

/// The width of the Run menu and the process menu.
const RUN_MENU_WIDTH: f32 = 260.;
const PROCESS_MENU_WIDTH: f32 = 230.;

/// What the sidebar's session card says.
struct Card {
    icon: CardIcon,
    title: SharedString,
    state: SharedString,
    tone: Hsla,
    fill: Hsla,
    line: Option<SharedString>,
    actions: Vec<AnyElement>,
}

enum CardIcon {
    Bug,
    Dot(Hsla),
    Alert,
    Spinner,
    /// An agent's mark: the session it drives.
    Role(Role),
}

impl RunPage {
    pub(crate) fn render_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = tokens(cx);
        let header = h_flex()
            .flex_none()
            .h(px(44.))
            .pl(px(14.))
            .pr(px(10.))
            .gap(px(8.))
            .border_b_1()
            .border_color(t.veil(0x0f))
            .child(
                div()
                    .id("run-menu-title")
                    .control(accesskit::Role::Button, "Every way to start the project", &t)
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text)
                    .cursor_pointer()
                    .child("Run")
                    .managed_tooltip(|window, cx| Tooltip::new("Every way to start the project").build(window, cx))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        // Under the header, 84px in (frame "Run tab · tests,
                        // tasks and processes", Run ▾).
                        let origin = this.sidebar_origin.get();
                        this.open_run_menu(origin + point(px(84.), px(39.)), window, cx)
                    })),
            )
            .child(div().flex_1())
            .child(Btn::new("run-run", "Run").icon(IconName::Play).tooltip("Run without the debugger (Ctrl+F5)").on_click(
                cx.listener(|this, _, window, cx| this.run_program(window, cx)),
            ))
            .child(Btn::new("run-debug", "Debug").icon(IconName::Bug).tooltip("Debug (F5)").on_click(cx.listener(
                |this, _, window, cx| this.debug_program(window, cx),
            )));
        let card = self.session_card(&t, cx).map(|card| render_card(card, &t));
        let adapter = self.render_needs_adapter(&t, cx);
        let nothing = self.nothing_to_run(cx).then(|| self.render_nothing(&t, cx));
        // With nothing set up, the card lists what setting up would add in
        // their place.
        let (tasks, tests) = if nothing.is_some() {
            (None, None)
        } else {
            // The app's test list may be another project's until its run ends.
            (self.render_tasks(&t, cx), self.tests_are_ours(cx).then(|| self.render_tests(&t, window, cx)))
        };
        let background = self.render_background(&t, cx);
        let origin = self.sidebar_origin.clone();
        v_flex()
            .size_full()
            .bg(t.chrome_bg)
            .child(
                canvas(move |bounds, _, _| origin.set(bounds.origin), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            .child(header)
            .children(card)
            .children(adapter)
            .children(nothing)
            .child(
                div()
                    .id("run-sidebar-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(v_flex().w_full().pb(px(8.)).children(tasks).children(tests)),
            )
            .children(background)
            .into_any_element()
    }

    /// Nothing set up at all (once that is read): no run target, no tasks,
    /// no tests and no launch.json configuration. A project with any of
    /// them (a Make or Node project, one with only tests) shows them.
    fn nothing_to_run(&self, cx: &App) -> bool {
        if self.debugging(cx) || self.program.read(cx).is_active() || !build::targets_read(cx) {
            return false;
        }
        let tests = self.tests_are_ours(cx) && self.tests.read(cx).projects.iter().any(|entry| !entry.packages.is_empty());
        build::run_target(cx).is_none_or(|(_, options, _)| options.targets.is_empty())
            && self.task_commands.is_empty()
            && self.more_tasks.is_empty()
            && !tests
            && !self.has_launch_configs(cx)
    }

    /// Whether launch.json has a configuration dove can use (read again
    /// only once the file changed).
    fn has_launch_configs(&self, cx: &App) -> bool {
        let root = self.root(cx);
        let modified = [".dove", ".vscode"]
            .iter()
            .find_map(|dir| std::fs::metadata(root.join(dir).join("launch.json")).and_then(|meta| meta.modified()).ok());
        if let Some((read, has)) = self.launch_configs.get()
            && read == modified
        {
            return has;
        }
        let has = modified.is_some() && dove_dap::launch::load_file(&root, None).is_ok_and(|configs| !configs.is_empty());
        self.launch_configs.set(Some((modified, has)));
        has
    }

    /// "Can't start the debugger" (frame "Run tab · empty, loading and error
    /// states"): what is missing, installing it in one step, or running
    /// without it.
    fn render_needs_adapter(&self, t: &Tokens, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (adapter, installing) = match self.debug.read(cx).phase() {
            DebugPhase::NeedsAdapter { adapter, .. } => (*adapter, false),
            DebugPhase::Installing { adapter, .. } => (*adapter, true),
            _ => return None,
        };
        let language = match adapter {
            dove_dap::AdapterId::LldbDap | dove_dap::AdapterId::CodeLldb if self.root(cx).join("Cargo.toml").exists() => "Rust",
            dove_dap::AdapterId::LldbDap | dove_dap::AdapterId::CodeLldb => "C and C++",
            dove_dap::AdapterId::Delve => "Go",
            dove_dap::AdapterId::Debugpy => "Python",
            dove_dap::AdapterId::JsDebug => "JavaScript",
            dove_dap::AdapterId::Netcoredbg => ".NET",
        };
        let name = debugger_name(adapter);
        let install = if installing {
            h_flex()
                .gap(px(6.))
                .child(spinner(13., t.text_secondary))
                .child(div().text_size(px(12.)).text_color(t.text_secondary).child(format!("Installing {name}…")))
                .into_any_element()
        } else {
            h_flex()
                .gap(px(6.))
                .pt(px(2.))
                .child(Btn::new("adapter-install", format!("Install {name}")).primary().small().on_click(cx.listener(|this, _, _, cx| {
                    this.debug.update(cx, |store, cx| store.install_adapter(cx));
                })))
                .child(div().text_size(px(11.5)).text_color(t.text_muted).child("about 1 min"))
                .into_any_element()
        };
        Some(
            v_flex()
                .flex_none()
                .w_full()
                .p(px(10.))
                .gap(px(7.))
                .border_b_1()
                .border_color(t.veil(0x0f))
                .child(
                    v_flex()
                        .w_full()
                        .py(px(10.))
                        .px(px(12.))
                        .gap(px(7.))
                        .rounded(px(9.))
                        .bg(with_alpha(t.red, 0x14))
                        .border_1()
                        .border_color(with_alpha(t.red, 0x59))
                        .child(
                            h_flex()
                                .gap(px(7.))
                                .child(Icon::new(IconName::TriangleAlert).size(px(12.)).text_color(t.red))
                                .child(div().text_size(px(12.5)).line_height(px(17.)).font_weight(FontWeight::SEMIBOLD).text_color(t.text).child("Can't start the debugger")),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .line_height(px(17.))
                                .text_color(t.text_secondary)
                                .child(format!("{name} isn't installed. Dove needs it to debug {language} on this computer.")),
                        )
                        .child(install),
                )
                .child(
                    div()
                        .id("adapter-run-without")
                        .control(accesskit::Role::Button, "Run without the debugger", t)
                        .px(px(2.))
                        .text_size(px(12.))
                        .text_color(t.blue)
                        .cursor_pointer()
                        .child("Run without the debugger")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.debug.update(cx, |store, cx| {
                                store.cancel_install(cx);
                                store.dismiss(cx);
                            });
                            this.run_program(window, cx);
                        })),
                )
                .into_any_element(),
        )
    }

    fn session_card(&self, t: &Tokens, cx: &mut Context<Self>) -> Option<Card> {
        let store = self.debug.read(cx);
        let run_label = program::run_label(cx);
        // Its own program's name: Run's target follows the project shown.
        let label = match store.phase() {
            DebugPhase::Starting { config } => program::session_title(&config.name, run_label.as_deref()),
            DebugPhase::Live(live) => program::session_title(&live.config.name, run_label.as_deref()),
            _ => run_label.unwrap_or_else(|| SharedString::new_static("Debug")),
        };
        let debug_card = match store.phase() {
            DebugPhase::Idle | DebugPhase::Ended { .. } => None,
            DebugPhase::Preparing | DebugPhase::Starting { .. } => Some(Card {
                icon: CardIcon::Spinner,
                title: label.clone(),
                state: "starting".into(),
                tone: t.text_muted,
                fill: t.veil(0x00),
                line: None,
                actions: vec![self.stop_debug_button()],
            }),
            DebugPhase::Building { config, .. } => Some(Card {
                icon: CardIcon::Spinner,
                title: config.name.clone().into(),
                state: "building".into(),
                tone: t.text_muted,
                fill: t.veil(0x00),
                line: None,
                actions: vec![self.stop_debug_button()],
            }),
            DebugPhase::NeedsAdapter { .. } | DebugPhase::Installing { .. } => None,
            DebugPhase::Live(live) => Some(match &live.status {
                Status::Paused { reason, text } => {
                    let place = live
                        .selected_frame()
                        .and_then(|frame| {
                            let path = frame.source.as_ref()?.path.as_ref()?;
                            let name = std::path::Path::new(path).file_name()?.to_string_lossy().into_owned();
                            Some(format!("{name} line {}", frame.line))
                        })
                        .unwrap_or_default();
                    let line = match reason.as_ref() {
                        "breakpoint" | "function breakpoint" | "data breakpoint" => format!("Breakpoint in {place}"),
                        "exception" | "panic" => text.clone().map_or_else(|| format!("Stopped on an error in {place}"), |text| text.to_string()),
                        "step" => format!("Stepped to {place}"),
                        "pause" => format!("Paused in {place}"),
                        "entry" => "Stopped at the start".to_owned(),
                        other => format!("{} in {place}", sentence(other)),
                    };
                    Card {
                        icon: CardIcon::Bug,
                        title: label.clone(),
                        state: "paused".into(),
                        tone: t.yellow,
                        fill: with_alpha(t.yellow, 0x0d),
                        line: Some(line.into()),
                        actions: Vec::new(),
                    }
                }
                Status::Running => Card {
                    icon: CardIcon::Bug,
                    title: label.clone(),
                    state: "running".into(),
                    tone: t.green,
                    fill: with_alpha(t.green, 0x0d),
                    line: None,
                    actions: vec![self.stop_debug_button()],
                },
            }),
        };
        // An agent's session: "Tester · dove-git tests" with its mark.
        let debug_card = match (debug_card, debugger::driver::agent(store, cx).filter(|agent| !agent.taken)) {
            (Some(card), Some(agent)) => Some(Card { icon: CardIcon::Role(agent.role), title: format!("{} \u{b7} {}", agent.name, card.title).into(), ..card }),
            (card, _) => card,
        };
        if debug_card.is_some() {
            return debug_card;
        }
        let program = self.program.read(cx);
        let title = program.label().clone();
        let restart = || {
            card_action("program-restart", IconName::RotateCcw, "Restart", t.text, t)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.explain = None;
                    this.program.update(cx, |program, cx| program.restart(cx));
                    this.show_output(OutputSource::Program, window, cx);
                }))
                .into_any_element()
        };
        Some(match program.phase() {
            ProgramPhase::Idle => return None,
            ProgramPhase::Building { .. } => Card {
                icon: CardIcon::Spinner,
                title,
                state: "building".into(),
                tone: t.text_muted,
                fill: t.veil(0x00),
                line: None,
                actions: vec![self.stop_program_button(t)],
            },
            ProgramPhase::Running { started, .. } => Card {
                icon: CardIcon::Dot(t.green),
                title,
                state: format!("running · {}", short_age(started.elapsed())).into(),
                tone: t.green,
                fill: with_alpha(t.green, 0x0d),
                line: None,
                actions: vec![restart(), self.stop_program_button(t)],
            },
            ProgramPhase::BuildFailed { run } => {
                let errors = self
                    .builds
                    .read(cx)
                    .run()
                    .filter(|build| build.id == *run)
                    .map_or(0, |build| build.reported().iter().filter(|diagnostic| diagnostic.severity == dove_build::Severity::Error).count());
                Card {
                    icon: CardIcon::Alert,
                    title,
                    state: "didn't start".into(),
                    tone: t.red,
                    fill: with_alpha(t.red, 0x0d),
                    line: Some(match errors {
                        0 => "The build failed".into(),
                        1 => "The build failed with 1 error".into(),
                        n => format!("The build failed with {n} errors").into(),
                    }),
                    actions: Vec::new(),
                }
            }
            ProgramPhase::Failed { message } => Card {
                icon: CardIcon::Alert,
                title,
                state: "didn't start".into(),
                tone: t.red,
                fill: with_alpha(t.red, 0x0d),
                line: Some(message.clone()),
                actions: Vec::new(),
            },
            ProgramPhase::Ended { ended, after, stopped, panic, .. } => {
                let crashed = program.phase().crashed();
                let (state, tone, fill) = if crashed {
                    ("crashed", t.red, with_alpha(t.red, 0x0d))
                } else if *stopped {
                    ("stopped", t.text_muted, t.veil(0x00))
                } else {
                    ("exited", t.text_muted, t.veil(0x00))
                };
                let line = match *ended {
                    _ if *stopped => format!("Stopped after {}", long_age(*after)),
                    dove_os::process::Ended::Code(code) => format!("Exited with code {code} after {}", long_age(*after)),
                    ended => match program::ended_words(ended) {
                        Some(words) => format!("Ended after {} ({words})", long_age(*after)),
                        None => format!("Ended after {}", long_age(*after)),
                    },
                };
                let mut actions = vec![restart()];
                if crashed || panic.is_some() {
                    actions.push(
                        Btn::new("program-debug", "Run in debugger")
                            .icon(IconName::Bug)
                            .on_click(cx.listener(|this, _, window, cx| this.debug_program(window, cx)))
                            .into_any_element(),
                    );
                }
                Card {
                    icon: if crashed { CardIcon::Alert } else { CardIcon::Dot(t.text_faint) },
                    title,
                    state: state.into(),
                    tone,
                    fill,
                    line: Some(line.into()),
                    actions,
                }
            }
        })
    }

    fn stop_debug_button(&self) -> AnyElement {
        Btn::new("debug-stop", "Stop")
            .icon(IconName::Square)
            .on_click(|_, window, cx| window.dispatch_action(Box::new(debugger::StopDebugging), cx))
            .into_any_element()
    }

    fn stop_program_button(&self, t: &Tokens) -> AnyElement {
        let program = self.program.downgrade();
        card_action("program-stop", IconName::Square, "Stop", t.red, t)
            .on_click(move |_, _, cx| {
                let _ = program.update(cx, |program, cx| program.stop(cx));
            })
            .into_any_element()
    }

    /// "Nothing set up to run yet": what dove found and could add.
    fn render_nothing(&self, t: &Tokens, cx: &mut Context<Self>) -> AnyElement {
        let manifest = build::run_target(cx).map(|(project, _, _)| match project.system {
            dove_build::System::Cargo => "Cargo.toml",
            dove_build::System::Go => "go.mod",
            dove_build::System::CMake { .. } => "CMakeLists.txt",
            _ => "the build files",
        });
        let text: SharedString = match manifest {
            Some(manifest) => format!("Dove found {manifest} and can set up run and test commands for you.").into(),
            None => "Dove found no build files it knows. AI can read the project and set up run and test commands.".into(),
        };
        let mut found: Vec<SharedString> = Vec::new();
        if let Some((_, options, _)) = build::run_target(cx) {
            for target in &options.targets {
                for config in &options.configs {
                    found.push(format!("{} · {} build", target.name, config.name.to_lowercase()).into());
                }
            }
        }
        let packages = self.tests.read(cx).projects.iter().map(|entry| entry.packages.len()).sum::<usize>();
        if packages > 0 {
            // Cargo's packages are crates.
            let noun = match (manifest, packages) {
                (Some("Cargo.toml"), 1) => "crate",
                (Some("Cargo.toml"), _) => "crates",
                (_, 1) => "package",
                _ => "packages",
            };
            found.push(format!("Tests for {packages} {noun}").into());
        }
        found.extend(self.task_commands.iter().filter(|(job, _)| *job == Job::Check).map(|(_, command)| command.clone()));
        found.extend(self.more_tasks.iter().filter(|plan| plan.job == Job::Check).map(|plan| SharedString::from(plan.command.clone())));
        v_flex()
            .flex_none()
            .w_full()
            .child(
                v_flex()
                    .w_full()
                    .items_center()
                    .gap(px(10.))
                    .pt(px(30.))
                    .px(px(16.))
                    .pb(px(12.))
                    .child(empty_icon(IconName::Play, 15., t))
                    .child(div().text_size(px(13.5)).font_weight(FontWeight::SEMIBOLD).text_color(t.text).child("Nothing set up to run yet"))
                    .child(
                        div()
                            .w(px(220.))
                            .text_center()
                            .text_size(px(12.5))
                            .line_height(px(18.))
                            .text_color(t.text_muted)
                            .child(text),
                    )
                    .child(
                        h_flex().pt(px(4.)).child(Btn::new("run-add-config", "Add one yourself").on_click(cx.listener(
                            |this, _, window, cx| this.add_configuration(window, cx),
                        ))),
                    )
                    .child(ai_button("run-set-up", "Set up from this project", t).on_click(cx.listener(|this, _, window, cx| {
                        this.set_up_from_project(window, cx)
                    }))),
            )
            .when(!found.is_empty(), |this| {
                this.child(
                    v_flex()
                        .w_full()
                        .gap(px(4.))
                        .pt(px(12.))
                        .px(px(16.))
                        .pb(px(12.))
                        .border_t_1()
                        .border_color(t.veil(0x12))
                        .child(section_text("IT WOULD ADD", t))
                        .children(found.into_iter().map(|line| {
                            h_flex()
                                .gap(px(7.))
                                .child(Icon::new(IconName::Check).size(px(14.)).text_color(t.text_muted))
                                .child(div().text_size(px(12.)).text_color(t.text_secondary).child(line))
                        })),
                )
            })
            .into_any_element()
    }

    /// The TASKS section, when the project has any.
    fn render_tasks(&self, t: &Tokens, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.task_commands.is_empty() && self.more_tasks.is_empty() {
            return None;
        }
        let builds = self.builds.read(cx);
        let current = builds.run().filter(|run| !run.by_agent()).map(|run| (run.job, run.outcome().is_none(), run.elapsed_time()));
        let current_task = builds.run().filter(|run| !run.by_agent()).and_then(|run| run.task().cloned());
        let tests = self.tests.read(cx);
        let total = tests.counts().total;
        let tests_running = tests.is_running();
        let rows = self.task_commands.iter().map(|(job, command)| {
            let job = *job;
            let running = match job {
                Job::Test => tests_running,
                _ => current_task.is_none() && current.is_some_and(|(current, running, _)| current == job && running),
            };
            let trailing: Option<SharedString> = if running {
                current.filter(|(current, ..)| *current == job).map(|(.., elapsed)| short_age(elapsed).into())
            } else {
                match job {
                    Job::Test if total > 0 => Some(format!("{total} tests").into()),
                    Job::Test => None,
                    _ => builds.last_duration(job).map(|duration| format!("{}s", duration.as_secs().max(1)).into()),
                }
            };
            h_flex()
                .id(("run-task", job as usize))
                .control(accesskit::Role::Button, if running { format!("{command}, running: show its output") } else { format!("Run {command}") }, t)
                .w_full()
                .h(px(26.))
                .px(px(10.))
                .gap(px(8.))
                .rounded(px(6.))
                .cursor_pointer()
                .hover(|style| style.bg(t.veil(0x0a)))
                .child(if running {
                    spinner(15., t.text_secondary).into_any_element()
                } else {
                    Icon::new(IconName::Play).size(px(15.)).text_color(t.text_secondary).into_any_element()
                })
                .child(div().font_family(t.mono_font.clone()).text_size(px(12.)).text_color(t.text).child(command.clone()))
                .child(div().flex_1())
                .children(trailing.map(|text| div().text_size(px(11.5)).text_color(t.text_muted).child(text)))
                .managed_tooltip(move |window, cx| Tooltip::new(if running { "Show its output" } else { "Run it" }).build(window, cx))
                .on_click(cx.listener(move |this, _, window, cx| {
                    if running {
                        if job == Job::Test {
                            this.show_tab(BottomTab::Tests, window, cx);
                        } else {
                            this.show_output(OutputSource::Task, window, cx);
                        }
                    } else {
                        this.run_task(job, window, cx);
                    }
                }))
        });
        // The project's other tasks (cargo clippy, package scripts).
        let more = self.more_tasks.iter().enumerate().map(|(ix, plan)| {
            let command = SharedString::from(plan.command.clone());
            let mine = current_task.as_ref() == Some(&command);
            let running = mine && current.is_some_and(|(_, running, _)| running);
            let trailing: Option<SharedString> = if running {
                current.map(|(.., elapsed)| short_age(elapsed).into())
            } else {
                builds.last_task_duration(&command).map(|duration| format!("{}s", duration.as_secs().max(1)).into())
            };
            h_flex()
                .id(("run-more-task", ix))
                .control(accesskit::Role::Button, if running { format!("{command}, running: show its output") } else { format!("Run {command}") }, t)
                .w_full()
                .h(px(26.))
                .px(px(10.))
                .gap(px(8.))
                .rounded(px(6.))
                .cursor_pointer()
                .hover(|style| style.bg(t.veil(0x0a)))
                .child(if running {
                    spinner(15., t.text_secondary).into_any_element()
                } else {
                    Icon::new(IconName::Play).size(px(15.)).text_color(t.text_secondary).into_any_element()
                })
                .child(div().font_family(t.mono_font.clone()).text_size(px(12.)).text_color(t.text).child(command))
                .child(div().flex_1())
                .children(trailing.map(|text| div().text_size(px(11.5)).text_color(t.text_muted).child(text)))
                .managed_tooltip(move |window, cx| Tooltip::new(if running { "Show its output" } else { "Run it" }).build(window, cx))
                .on_click(cx.listener(move |this, _, window, cx| {
                    if running {
                        this.show_output(OutputSource::Task, window, cx);
                    } else {
                        this.run_more_task(ix, window, cx);
                    }
                }))
        });
        let rows: Vec<AnyElement> = rows.map(IntoElement::into_any_element).chain(more.map(IntoElement::into_any_element)).collect();
        Some(
            v_flex()
                .w_full()
                .child(section(h_flex().child(section_text("TASKS", t)), t))
                .child(v_flex().w_full().px(px(6.)).gap(px(1.)).children(rows))
                .into_any_element(),
        )
    }

    /// The groups open in the tree: the ones the user opened, and those
    /// holding a failed or running test unless the user closed them.
    fn open_groups(&self, cx: &App) -> HashSet<GroupKey> {
        let store = self.tests.read(cx);
        let mut open = self.opened.clone();
        let single = store.projects.iter().map(|entry| entry.packages.len()).sum::<usize>() == 1;
        for entry in &store.projects {
            let project = GroupKey::Project(entry.key.clone());
            let busy = |cases: Vec<usize>| cases.into_iter().any(|case| matches!(entry.states.get(case), Some(State::Failed | State::Running)));
            for package in &entry.packages {
                let key = GroupKey::Package(entry.key.clone(), package.name.clone());
                if (single || busy(package.cases().collect())) && !self.closed.contains(&key) {
                    open.insert(key);
                    if !self.closed.contains(&project) {
                        open.insert(project.clone());
                    }
                }
                for module in &package.modules {
                    let key = GroupKey::Module(entry.key.clone(), package.name.clone(), module.name.clone());
                    if (single || busy(module.cases.clone())) && !self.closed.contains(&key) {
                        open.insert(key);
                    }
                }
            }
        }
        open
    }

    fn toggle_group(&mut self, key: GroupKey, open: bool, cx: &mut Context<Self>) {
        if open {
            self.opened.remove(&key);
            self.closed.insert(key);
        } else {
            self.closed.remove(&key);
            self.opened.insert(key);
        }
        cx.notify();
    }

    fn render_tests(&mut self, t: &Tokens, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let store = self.tests.read(cx);
        let counts = store.counts();
        let running = store.is_running();
        let discovering = store.is_discovering();
        // The header: "32 passed · 2 failed", or the run's progress and Stop.
        let mut header = h_flex().w_full().gap(px(6.)).child(section_text("TESTS", t)).child(div().flex_1());
        let mut bar = None;
        if running {
            let (done, planned) = store.progress().unwrap_or((0, 0));
            let label = if planned > 0 { format!("{done} of {planned}") } else { format!("{done} done") };
            header = header.child(div().text_size(px(11.5)).text_color(t.text_secondary).child(label)).child(
                div()
                    .id("tests-stop")
                    .control(accesskit::Role::Button, "Stop the tests", t)
                    .text_size(px(11.5))
                    .text_color(t.red)
                    .cursor_pointer()
                    .child("Stop")
                    .on_click(listen(self.weak.clone(), |this, _, _, cx| this.tests.update(cx, |store, cx| store.stop(cx)))),
            );
            let fraction = if planned > 0 { done as f32 / planned as f32 } else { 0. };
            bar = Some(progress_bar(fraction, 3., t));
        } else if discovering && store.projects.iter().all(|entry| entry.cases.is_empty()) {
            header = header.child(div().text_size(px(11.5)).text_color(t.text_muted).child("finding…"));
        } else if counts.total > 0 && self.test_filter == TestFilter::All {
            // Before any run: how many there are.
            let mut parts = Vec::new();
            if counts.passed + counts.failed == 0 {
                parts.push(format!("{} {}", counts.total, if counts.total == 1 { "test" } else { "tests" }));
            } else {
                parts.push(format!("{} passed", counts.passed));
            }
            let failed = counts.failed > 0;
            if failed {
                parts.push(format!("{} failed", counts.failed));
            }
            // One click on the counts narrows the list to the failed tests
            // (the All · Failed switch then takes their place).
            header = header.child(
                div()
                    .id("tests-counts")
                    .control(accesskit::Role::Button, "Show only failed tests", t)
                    .text_size(px(11.5))
                    .text_color(t.text_muted)
                    .child(parts.join(" · "))
                    .when(failed, |this| {
                        this.cursor_pointer()
                            .hover(|style| style.text_color(t.text_secondary))
                            .managed_tooltip(|window, cx| Tooltip::new("Show only failed tests").build(window, cx))
                            .on_click(listen(self.weak.clone(), |this, _, _, cx| {
                                this.test_filter = TestFilter::Failed;
                                cx.notify();
                            }))
                    }),
            );
        } else if counts.total == 0 && !discovering && !store.projects.is_empty() {
            header = header.child(div().text_size(px(11.5)).text_color(t.text_muted).child("0 tests"));
        }
        if self.test_filter != TestFilter::All {
            header = header.child(self.filter_segment(counts.failed, t, cx));
        }
        let body = if discovering && store.projects.iter().all(|entry| entry.cases.is_empty()) {
            self.render_finding(t, cx)
        } else {
            self.render_tree(t, window, cx)
        };
        let store = self.tests.read(cx);
        let footer = (self.test_filter == TestFilter::Failed && counts.failed > 0).then(|| {
            let hidden = counts.total.saturating_sub(counts.failed);
            // 1px under the list and between its two rows, as the list's
            // own rows (frame "Run tab · tests, tasks and processes", Show
            // only failed tests).
            v_flex()
                .w_full()
                .pt(px(1.))
                .gap(px(1.))
                .child(
                    h_flex().px(px(16.)).pt(px(8.)).child(
                        Btn::new("run-failed-tests", if counts.failed == 1 { "Run 1 failed test".to_owned() } else { format!("Run {} failed tests", counts.failed) })
                            .icon(IconName::Play)
                            .on_click(listen(self.weak.clone(), |this, _, window, cx| {
                                this.tests.update(cx, |store, cx| store.run(Request::Failed, cx));
                                this.show_tab(BottomTab::Tests, window, cx);
                            })),
                    ),
                )
                .when(hidden > 0, |this| {
                    this.child(
                        div()
                            .px(px(16.))
                            .pt(px(8.))
                            .text_size(px(11.5))
                            .text_color(t.text_muted)
                            .child(format!("{hidden} passing {} hidden", if hidden == 1 { "test" } else { "tests" })),
                    )
                })
        });
        let _ = store;
        v_flex()
            .w_full()
            .child(section(header, t))
            .children(bar.map(|bar| div().w_full().px(px(6.)).pb(px(6.)).child(bar)))
            .child(body)
            .children(footer)
            .into_any_element()
    }

    /// All · Failed · Agents' over the test list.
    fn filter_segment(&self, failed: u32, t: &Tokens, _cx: &App) -> AnyElement {
        let item = |id: &'static str, label: &'static str, count: Option<u32>, filter: TestFilter| {
            let selected = self.test_filter == filter;
            h_flex()
                .id(id)
                .control(accesskit::Role::Tab, match count.filter(|count| *count > 0) { Some(count) => format!("{label}, {count}"), None => label.to_owned() }, t)
                .aria_selected(selected)
                .gap(px(4.))
                .py(px(2.))
                .px(px(8.))
                .rounded(px(5.))
                .when(selected, |this| this.bg(t.veil(0x1a)))
                .cursor_pointer()
                .text_size(px(11.5))
                .text_color(if selected { t.text } else { t.text_secondary })
                .when(selected, |this| this.font_weight(FontWeight::MEDIUM))
                .child(label)
                .children(count.filter(|count| *count > 0).map(|count| div().text_size(px(11.)).text_color(t.red).child(count.to_string())))
                .on_click(listen(self.weak.clone(), move |this, _, _, cx| {
                    this.test_filter = filter;
                    cx.notify();
                }))
        };
        h_flex()
            .flex_none()
            .p(px(2.))
            .gap(px(2.))
            .rounded(px(6.))
            .bg(t.veil(0x0d))
            .child(item("tests-all", "All", None, TestFilter::All))
            .child(item("tests-failed", "Failed", Some(failed), TestFilter::Failed))
            .when(!self.handed.is_empty(), |this| this.child(item("tests-agents", "Agents'", None, TestFilter::Agents)))
            .into_any_element()
    }

    /// While the tests are being found: how far compiling the test binaries
    /// is ("64%", from the last discovery's count), and skeleton rows.
    fn render_finding(&self, t: &Tokens, cx: &App) -> AnyElement {
        let skeleton_row = |ix: usize, indent: f32, width: f32| {
            h_flex()
                .w_full()
                .h(px(24.))
                .pl(px(indent))
                .pr(px(10.))
                .gap(px(7.))
                .child(skeleton(("tests-skel-icon", ix), px(14.).into(), 12., t, cx))
                .child(skeleton(("tests-skel-text", ix), px(width).into(), 9., t, cx))
        };
        let compiling = self.tests.read(cx).compiling();
        let (label, detail) = match compiling {
            Some((_, Some(percent))) => ("Compiling test binaries", Some(format!("{percent}%"))),
            Some((done, None)) => ("Compiling test binaries", Some(format!("{done} built"))),
            None => ("Finding the tests", None),
        };
        let bar = compiling.and_then(|(_, percent)| percent).map(|percent| progress_bar(percent as f32 / 100., 3., t));
        v_flex()
            .w_full()
            .px(px(6.))
            .gap(px(1.))
            .child(
                v_flex()
                    .w_full()
                    .pt(px(2.))
                    .px(px(8.))
                    .pb(px(8.))
                    .gap(px(6.))
                    .child(
                        h_flex()
                            .w_full()
                            .gap(px(6.))
                            .child(spinner(13., t.text_secondary))
                            .child(div().text_size(px(12.)).text_color(t.text_secondary).child(label))
                            .child(div().flex_1())
                            .children(detail.map(|detail| div().text_size(px(11.5)).text_color(t.text_muted).child(detail))),
                    )
                    .children(bar),
            )
            .child(skeleton_row(0, 10., 110.))
            .child(skeleton_row(1, 38., 150.))
            .child(skeleton_row(2, 38., 130.))
            .child(skeleton_row(3, 38., 90.))
            .child(skeleton_row(4, 38., 140.))
            .into_any_element()
    }

    fn render_tree(&mut self, t: &Tokens, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let expanded = self.open_groups(cx);
        let store = self.tests.read(cx);
        let views: Vec<ProjectView<'_>> = store
            .projects
            .iter()
            .map(|entry| ProjectView {
                key: &entry.key,
                cases: &entry.cases,
                packages: &entry.packages,
            })
            .collect();
        let status = match self.test_filter {
            TestFilter::Failed => StatusFilter::Failed,
            _ => StatusFilter::All,
        };
        let view = View {
            expanded: &expanded,
            query: "",
            status,
            group_projects: store.projects.len() > 1,
            group_modules: true,
            hide_passed: false,
        };
        let mut rows = tree::rows(&views, &view, |project, case| store.projects[project].states[case]);
        if self.test_filter == TestFilter::Agents {
            let handed: HashSet<(&str, &str)> = self.handed.iter().map(|handed| (handed.project.as_str(), handed.id.as_str())).collect();
            rows = keep_cases(rows, |project, case| {
                let entry = &store.projects[project];
                handed.contains(&(entry.key.as_str(), entry.cases[case].id.as_str()))
            });
        }
        let mut elements: Vec<AnyElement> = Vec::with_capacity(rows.len());
        for (ix, row) in rows.iter().enumerate() {
            elements.push(match *row {
                Row::Project { project, depth, expanded, summary } => {
                    let entry = &store.projects[project];
                    let key = GroupKey::Project(entry.key.clone());
                    self.group_row(ix, depth, entry.project.name.clone().into(), expanded, summary, key, t, cx)
                }
                Row::Package { project, package, depth, expanded, summary } => {
                    let entry = &store.projects[project];
                    let name = entry.packages[package].name.clone();
                    let key = GroupKey::Package(entry.key.clone(), name.clone());
                    self.group_row(ix, depth, name.into(), expanded, summary, key, t, cx)
                }
                Row::Module { project, package, module, depth, expanded, summary } => {
                    let entry = &store.projects[project];
                    let package = &entry.packages[package];
                    let name = package.modules[module].name.clone();
                    let key = GroupKey::Module(entry.key.clone(), package.name.clone(), name.clone());
                    self.group_row(ix, depth, name.into(), expanded, summary, key, t, cx)
                }
                Row::Case { project, case, depth, state } => self.case_row(ix, project, case, depth, state, t, cx),
            });
        }
        // A project whose discovery found nothing: its packages (or the
        // project), each saying where it looked.
        let mut empty: Vec<AnyElement> = Vec::new();
        for entry in store.projects.iter().filter(|entry| entry.cases.is_empty() && entry.discovery == tests_pane::store::Discovering::Ready) {
            if entry.untested.is_empty() {
                empty.push(self.no_tests(entry.project.name.clone(), entry.project.kind, t, cx));
                continue;
            }
            for package in &entry.untested {
                let key = GroupKey::Package(entry.key.clone(), package.clone());
                let open = !self.closed.contains(&key);
                empty.push(self.group_row(rows.len() + empty.len(), 0, package.clone().into(), open, Summary::default(), key, t, cx));
                if open {
                    empty.push(self.no_tests(package.clone(), entry.project.kind, t, cx));
                }
            }
        }
        let failed: Vec<AnyElement> = store
            .projects
            .iter()
            .filter_map(|entry| match &entry.discovery {
                tests_pane::store::Discovering::Failed(message) => Some(
                    div()
                        .px(px(16.))
                        .py(px(4.))
                        .text_size(px(12.))
                        .line_height(px(17.))
                        .text_color(t.red)
                        .child(format!("Couldn't list the tests of {}: {message}", entry.project.name))
                        .into_any_element(),
                ),
                _ => None,
            })
            .collect();
        v_flex().w_full().px(px(6.)).gap(px(1.)).children(elements).children(empty).children(failed).into_any_element()
    }

    #[allow(clippy::too_many_arguments)] // Rows of one tree: each argument is the row's.
    fn group_row(
        &self,
        ix: usize,
        depth: u8,
        name: SharedString,
        expanded: bool,
        summary: Summary,
        key: GroupKey,
        t: &Tokens,
        _cx: &App,
    ) -> AnyElement {
        let trailing: Option<(String, Hsla)> = if expanded {
            None
        } else if summary.running > 0 {
            let waiting = summary.total - summary.passed - summary.failed - summary.skipped == summary.running;
            Some((if waiting && summary.passed + summary.failed == 0 { "waiting".into() } else { "running".into() }, t.text_muted))
        } else if summary.failed > 0 {
            Some((format!("{} failed", summary.failed), t.red))
        } else if summary.passed > 0 && summary.passed + summary.skipped == summary.total {
            Some((format!("{} passed", summary.passed), t.text_muted))
        } else {
            Some((format!("{} tests", summary.total), t.text_muted))
        };
        h_flex()
            .id(("test-group", ix))
            .control(accesskit::Role::TreeItem, match &trailing { Some((text, _)) => format!("{name}, {text}"), None => name.to_string() }, t)
            .aria_expanded(expanded)
            .w_full()
            .h(px(24.))
            .pl(px(10. + 14. * depth as f32))
            .pr(px(10.))
            .gap(px(7.))
            .rounded(px(6.))
            .cursor_pointer()
            .hover(|style| style.bg(t.veil(0x0a)))
            .child(
                Icon::new(if expanded { IconName::ChevronDown } else { IconName::ChevronRight })
                    .size(px(14.))
                    .text_color(t.text_muted),
            )
            .child(div().truncate().text_size(px(12.5)).text_color(t.text).child(name))
            .child(div().flex_1())
            .children(trailing.map(|(text, color)| div().flex_none().text_size(px(11.5)).text_color(color).child(text)))
            .on_click(listen(self.weak.clone(), move |this, _, _, cx| this.toggle_group(key.clone(), expanded, cx)))
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)] // Rows of one tree: each argument is the row's.
    fn case_row(&self, ix: usize, project: usize, case: usize, depth: u8, state: State, t: &Tokens, cx: &App) -> AnyElement {
        let store = self.tests.read(cx);
        let entry = &store.projects[project];
        let test = &entry.cases[case];
        let key = (entry.key.clone(), test.id.clone());
        let selected = self.selected_test.as_ref() == Some(&key) && self.tab == BottomTab::Tests;
        let fixing = self.fixing(&entry.key, &test.id, cx);
        let name: SharedString = test.name.rsplit("::").next().unwrap_or(&test.name).to_owned().into();
        let trailing = if fixing {
            Some(
                h_flex()
                    .gap(px(7.))
                    .child(role_icon(Role::Tester, 15., t))
                    .child(div().text_size(px(11.5)).text_color(t.text_muted).child("fixing"))
                    .into_any_element(),
            )
        } else if state == State::Running {
            Some(div().text_size(px(11.5)).text_color(t.text_muted).child("running").into_any_element())
        } else {
            None
        };
        let project_entry = entry.project.clone();
        let case_value = test.clone();
        let location = test.location.clone();
        let (run_key, debug_key) = (key.clone(), key.clone());
        let hover_button = |id: &'static str, icon: IconName, size: f32, tip: &'static str| {
            div()
                .id((id, ix))
                .control(accesskit::Role::Button, tip, t)
                .flex_none()
                .size(px(22.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.))
                .hover(|style| style.bg(t.veil(0x1f)))
                .child(Icon::new(icon).size(px(size)).text_color(t.text_secondary))
                // Under the button (frame "Run tab · tests, tasks and
                // processes", Hover a test).
                .managed_tooltip_at(gpui_kit::component::Placement::Bottom, move |window, cx| Tooltip::new(tip).build(window, cx))
        };
        let hovered = self.hovered_test == Some(ix);
        // A long name keeps its room and the buttons give theirs from the
        // right, down to Run (frame "Run tab · tests, tasks and processes",
        // Hover a test: "Open the test" is cut off by on_save_only_skips_live).
        let buttons = hovered.then(|| h_flex()
            .min_w(px(22.))
            .overflow_hidden()
            .gap(px(7.))
            .child(hover_button("test-run", IconName::Play, 15., "Run this test").on_click(listen(self.weak.clone(), move |this, _, window, cx| {
                cx.stop_propagation();
                let (project, id) = run_key.clone();
                this.tests.update(cx, |store, cx| store.run(Request::Cases(project, vec![id]), cx));
                this.show_tab(BottomTab::Tests, window, cx);
            })))
            .child(hover_button("test-debug", IconName::Bug, 15., "Debug this test").on_click(listen(self.weak.clone(), move |this, _, window, cx| {
                cx.stop_propagation();
                let _ = &debug_key;
                tests_pane::debug::start(project_entry.clone(), case_value.clone(), this.workspace(), window, cx);
                this.show_tab(BottomTab::Console, window, cx);
            })))
            .child(hover_button("test-open", IconName::FileText, 13., "Open the test").on_click(listen(self.weak.clone(), move |this, _, window, cx| {
                cx.stop_propagation();
                if let Some(location) = &location {
                    this.open_in_code(location.path.clone(), location.line, window, cx);
                }
            }))));
        h_flex()
            .when(hovered, |this| this.overflow_hidden())
            .id(("test-case", ix))
            .control(accesskit::Role::TreeItem, format!("{name}, {}", state_word(state)), t)
            .aria_selected(selected)
            .w_full()
            .on_hover(listen(self.weak.clone(), move |this, hovered: &bool, _, cx| {
                let row = hovered.then_some(ix);
                if this.hovered_test != row && (*hovered || this.hovered_test == Some(ix)) {
                    this.hovered_test = row;
                    cx.notify();
                }
            }))
            .h(px(24.))
            .pl(px(10. + 14. * depth as f32))
            .pr(px(6.))
            .gap(px(7.))
            .rounded(px(6.))
            .cursor_pointer()
            .when(selected, |this| this.bg(with_alpha(t.blue, 0x24)))
            .when(!selected, |this| this.hover(|style| style.bg(t.veil(0x0d))))
            .child(status_icon(state, t))
            .child(div().truncate().when(hovered, |this| this.flex_shrink_0()).text_size(px(12.5)).text_color(t.text).child(name))
            .child(div().flex_1())
            .children(trailing.map(|trailing| div().flex_none().pr(px(4.)).child(trailing)))
            .children(buttons)
            .on_click(listen(self.weak.clone(), move |this, _, window, cx| {
                let (project, id) = key.clone();
                this.selected_test = Some((project.clone(), id.clone()));
                this.tests.update(cx, |store, cx| store.select(Some(tests_pane::store::Selected::Case { project, id }), cx));
                this.show_tab(BottomTab::Tests, window, cx);
            }))
            .into_any_element()
    }

    /// "No tests in dove-terminal. Looked in src/ and tests/."
    fn no_tests(&self, name: String, kind: dove_tests::Kind, t: &Tokens, _cx: &App) -> AnyElement {
        let looked = match kind {
            dove_tests::Kind::Cargo => "src/ and tests/",
            dove_tests::Kind::Go => "its _test.go files",
            dove_tests::Kind::Pytest => "its test_*.py files",
            dove_tests::Kind::Vitest | dove_tests::Kind::Jest | dove_tests::Kind::NodeTest => "its *.test files",
            _ => "the project",
        };
        v_flex()
            .w_full()
            .gap(px(8.))
            .pt(px(8.))
            .pr(px(12.))
            .pb(px(8.))
            .pl(px(26.))
            .child(
                div()
                    .text_size(px(12.))
                    .line_height(px(17.))
                    .text_color(t.text_muted)
                    .child(format!("No tests in {name}. Looked in {looked}.")),
            )
            .child(h_flex().child(Btn::new(SharedString::from(format!("write-tests-{name}")), "Write tests with Tester").icon(IconName::FlaskConical).on_click(
                listen(self.weak.clone(), move |this, _, window, cx| {
                    let prompt = format!(
                        "{name} has no tests yet. Read its code and write the first tests for what matters most, in the project's usual style; run them and make them pass."
                    );
                    this.hand_to_agent(prompt, None, Vec::new(), window, cx);
                }),
            )))
            .into_any_element()
    }

    /// RUNNING IN THE BACKGROUND, when anything does.
    fn render_background(&self, t: &Tokens, cx: &mut Context<Self>) -> Option<AnyElement> {
        let root = self.root(cx);
        let background = self.background.read(cx);
        let rows: Vec<AnyElement> = background.listed(&root).map(|process| self.process_row(process, t, cx)).collect();
        if rows.is_empty() {
            return None;
        }
        Some(
            v_flex()
                .flex_none()
                .w_full()
                .gap(px(6.))
                .pt(px(10.))
                .px(px(14.))
                .pb(px(12.))
                .border_t_1()
                .border_color(t.veil(0x0f))
                .child(section_text("RUNNING IN THE BACKGROUND", t))
                .children(rows)
                .into_any_element(),
        )
    }

    fn process_row(&self, process: &Process, t: &Tokens, _cx: &App) -> AnyElement {
        let key = process.key;
        if let Some((port, owner)) = &process.port_taken {
            let says = match owner {
                Some(owner) => {
                    let since = owner.running_for.map(|running| format!(", started {} ago", background::coarse(running))).unwrap_or_default();
                    format!("Port {port} is in use by {} (pid {}){since}.", owner.name, owner.pid)
                }
                None => format!("Port {port} is in use."),
            };
            let next = port.saturating_add(1);
            return v_flex()
                .w_full()
                .gap(px(6.))
                .child(
                    h_flex()
                        .w_full()
                        .gap(px(8.))
                        .child(Icon::new(IconName::TriangleAlert).size(px(12.)).text_color(t.red))
                        .child(div().font_family(t.mono_font.clone()).text_size(px(12.)).text_color(t.text).truncate().child(process.command.clone()))
                        .child(div().flex_1())
                        .child(div().text_size(px(11.5)).text_color(t.red).child("stopped")),
                )
                .child(div().text_size(px(12.)).line_height(px(17.)).text_color(t.text_secondary).child(says))
                .child(
                    h_flex()
                        .gap(px(6.))
                        .when_some(owner.clone(), |this, owner| {
                            this.child(Btn::new(("bg-free", key as usize), format!("Stop pid {}", owner.pid)).on_click(listen(self.weak.clone(), 
                                move |this, _, _, cx| this.background.update(cx, |background, cx| background.free_port(key, cx)),
                            )))
                        })
                        .child(Btn::new(("bg-next-port", key as usize), format!("Use port {next}")).on_click(listen(self.weak.clone(), 
                            move |this, _, window, cx| {
                                let started = this.background.update(cx, |background, cx| background.restart(key, Some(next), cx));
                                match started {
                                    Ok(key) => this.show_output(OutputSource::Background(key), window, cx),
                                    Err(message) => crate::workspace::notify(window, cx, crate::project::NoticeLevel::Error, message),
                                }
                            },
                        )))
                        .child(Btn::new(("bg-dismiss", key as usize), "Dismiss").on_click(listen(self.weak.clone(), move |this, _, _, cx| {
                            this.background.update(cx, |background, cx| background.stop(key, cx))
                        }))),
                )
                .into_any_element();
        }
        let address = process.address();
        let menu_address = address.clone();
        h_flex()
            .id(("bg-process", key as usize))
            .w_full()
            .h(px(16.))
            .gap(px(8.))
            .cursor_pointer()
            .hover(|style| style.bg(t.veil(0x0d)))
            .child(div().flex_none().size(px(7.)).rounded_full().bg(t.green))
            .child(div().flex_none().font_family(t.mono_font.clone()).text_size(px(12.)).text_color(t.text).child(process.command.clone()))
            .children(address.map(|address| div().truncate().text_size(px(11.5)).text_color(t.text_muted).child(address)))
            .child(div().flex_1())
            .child(
                div()
                    .id(("bg-stop", key as usize))
                    .control(accesskit::Role::Button, "Stop", t)
                    .flex_none()
                    .text_size(px(11.5))
                    .text_color(t.red)
                    .cursor_pointer()
                    .child("Stop")
                    .on_click(listen(self.weak.clone(), move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.background.update(cx, |background, cx| background.stop(key, cx));
                    })),
            )
            .managed_tooltip(|window, cx| Tooltip::new("Show its output · right-click for more").build(window, cx))
            .on_click(listen(self.weak.clone(), move |this, _, window, cx| this.show_output(OutputSource::Background(key), window, cx)))
            .on_mouse_down(
                MouseButton::Right,
                listen(self.weak.clone(), move |this, event: &MouseDownEvent, window, cx| {
                    this.open_process_menu(key, menu_address.clone(), event.position, window, cx)
                }),
            )
            .into_any_element()
    }

    fn open_process_menu(&mut self, key: u64, address: Option<SharedString>, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.weak_entity();
        let mut items = Vec::new();
        if let Some(address) = address.clone() {
            let url = format!("http://{address}");
            items.push(MenuItem::new(format!("Open {address}")).icon(IconName::Globe).on_select(move |_, cx| cx.open_url(&url)));
        }
        let show = this.clone();
        items.push(MenuItem::new("Show output").icon(IconName::Terminal).on_select(move |window, cx| {
            let _ = show.update(cx, |this, cx| this.show_output(OutputSource::Background(key), window, cx));
        }));
        let restart = this.clone();
        items.push(MenuItem::new("Restart").icon(IconName::RotateCcw).on_select(move |window, cx| {
            let _ = restart.update(cx, |this, cx| {
                if let Ok(key) = this.background.update(cx, |background, cx| background.restart(key, None, cx)) {
                    this.show_output(OutputSource::Background(key), window, cx);
                }
            });
        }));
        if let Some(address) = address {
            let url = format!("http://{address}");
            items.push(
                MenuItem::new("Copy address")
                    .icon(IconName::Copy)
                    .on_select(move |_, cx| cx.write_to_clipboard(ClipboardItem::new_string(url.clone()))),
            );
        }
        items.push(MenuItem::separator());
        let stop = this;
        items.push(MenuItem::new("Stop").icon(IconName::Square).danger().on_select(move |_, cx| {
            let _ = stop.update(cx, |this, cx| this.background.update(cx, |background, cx| background.stop(key, cx)));
        }));
        // Above the pointer, its corner 4px right of it and 28px up (frame
        // "Run tab · tests, tasks and processes", Right-click a background
        // process).
        self.open_menu_at(items, point(position.x + px(4.), position.y - px(28.)), Anchor::BottomLeft, PROCESS_MENU_WIDTH, window, cx);
    }

    /// The Run menu: Run's configurations, the test packages, the
    /// project's dev servers, and setting more up.
    fn open_run_menu(&mut self, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.weak_entity();
        let mut items = Vec::new();
        if let Some((_, options, selection)) = build::run_target(cx) {
            let target = options.target(&selection).map(|target| target.name.clone());
            let config = options.config(&selection).map(|config| config.name.clone());
            for each in &options.targets {
                let configs: Vec<Option<String>> = if options.configs.is_empty() {
                    vec![None]
                } else {
                    options.configs.iter().map(|config| Some(config.name.clone())).collect()
                };
                for each_config in configs {
                    let label = match &each_config {
                        Some(config) => format!("{} · {} build", each.name, config.to_lowercase()),
                        None => each.name.clone(),
                    };
                    let picked = target.as_deref() == Some(each.name.as_str()) && each_config == config;
                    let selection = dove_build::Selection {
                        target: Some(each.name.clone()),
                        config: each_config.clone(),
                    };
                    let run = this.clone();
                    let mut item = MenuItem::new(label).icon(IconName::Play).check_icon(picked).on_select(move |window, cx| {
                        build::select_run(selection.clone(), cx);
                        let _ = run.update(cx, |this, cx| this.run_program(window, cx));
                    });
                    if picked {
                        item = item.kbd("F5");
                    }
                    items.push(item);
                }
            }
        }
        // launch.json's programs, run without the debugger (a Python script
        // with Python, a JavaScript file with Node: `program::without_debugger`).
        match dove_dap::launch::load_file(&self.root(cx), None) {
            Ok(configs) => {
                let runnable = configs.into_iter().filter(|config| config.request == dove_dap::RequestKind::Launch && config.program.is_some());
                for config in runnable {
                    let run = this.clone();
                    let (name, description) = (config.name.clone(), config.description.clone());
                    items.push(MenuItem::new(name).icon(IconName::Play).detail(description).on_select(move |window, cx| {
                        let config = config.clone();
                        let _ = run.update(cx, |this, cx| this.run_config(config, window, cx));
                    }));
                }
            }
            Err(error) => {
                let edit = this.clone();
                items.push(MenuItem::new("launch.json can't be read").icon(IconName::TriangleAlert).detail(error).on_select(move |window, cx| {
                    let _ = edit.update(cx, |this, cx| this.edit_configurations(window, cx));
                }));
            }
        }
        let tests = if self.tests_are_ours(cx) { self.tests.read(cx).projects.as_slice() } else { &[] };
        for entry in tests {
            for package in &entry.packages {
                let (project, package_name) = (entry.key.clone(), package.name.clone());
                let ids: Vec<String> = package.cases().map(|case| entry.cases[case].id.clone()).collect();
                let run = this.clone();
                items.push(MenuItem::new(format!("{package_name} tests")).icon(IconName::FlaskConical).on_select(move |window, cx| {
                    let request = Request::Cases(project.clone(), ids.clone());
                    let _ = run.update(cx, |this, cx| {
                        this.tests.update(cx, |store, cx| store.run(request, cx));
                        this.show_tab(BottomTab::Tests, window, cx);
                    });
                }));
            }
        }
        for (name, dir, script) in dev_scripts(&self.root(cx)) {
            let run = this.clone();
            let command = format!("npm run {script}");
            items.push(MenuItem::new(name).icon(IconName::Globe).detail(command.clone()).on_select(move |window, cx| {
                let (command, dir) = (command.clone(), dir.clone());
                let _ = run.update(cx, |this, cx| {
                    match this.background.update(cx, |background, cx| background.start(command, dir, Vec::new(), cx)) {
                        Ok(key) => this.show_output(OutputSource::Background(key), window, cx),
                        Err(message) => crate::workspace::notify(window, cx, crate::project::NoticeLevel::Error, message),
                    }
                });
            }));
        }
        if !items.is_empty() {
            items.push(MenuItem::separator());
        }
        let set_up = this.clone();
        items.push(MenuItem::new("Set up from this project").ai().on_select(move |window, cx| {
            let _ = set_up.update(cx, |this, cx| this.set_up_from_project(window, cx));
        }));
        let add = this.clone();
        items.push(MenuItem::new("Add a configuration…").icon(IconName::Plus).on_select(move |window, cx| {
            let _ = add.update(cx, |this, cx| this.add_configuration(window, cx));
        }));
        let edit = this;
        items.push(MenuItem::new("Edit configurations").icon(IconName::SlidersHorizontal).on_select(move |window, cx| {
            let _ = edit.update(cx, |this, cx| this.edit_configurations(window, cx));
        }));
        self.open_menu(items, position, RUN_MENU_WIDTH, window, cx);
    }

    /// Open the project's launch configurations (written first when there
    /// are none).
    pub(crate) fn edit_configurations(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = debugger::panel::launch_json(&self.root(cx), cx);
        self.open_in_code(path, 1, window, cx);
    }

    /// Add a configuration for what Run runs to launch.json and open it
    /// there, to make it what you want; the Run menu lists it.
    pub(crate) fn add_configuration(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match debugger::panel::add_configuration(&self.root(cx), cx) {
            Ok((path, line)) => self.open_in_code(path, line, window, cx),
            Err(message) => crate::workspace::notify(window, cx, crate::project::NoticeLevel::Error, message),
        }
    }

    /// Ask an agent to set the project's run and test commands up.
    pub(crate) fn set_up_from_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = "Set up how this project runs, debugs and tests in dove. Read its build files and docs, then write \
`.dove/launch.json` with a configuration for each program worth running (its program, arguments and working folder), \
and say which commands build, check and test it. Keep what is already there."
            .to_owned();
        self.hand_to_agent(prompt, None, Vec::new(), window, cx);
    }
}

/// The `dev`, `start` or `serve` script of each package.json in the
/// project folder and the folders right under it: the package's name (or
/// its folder's), its folder, and the script.
fn dev_scripts(root: &std::path::Path) -> Vec<(String, std::path::PathBuf, String)> {
    let mut dirs = vec![root.to_path_buf()];
    if let Ok(entries) = std::fs::read_dir(root) {
        dirs.extend(
            entries
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .map(|entry| entry.path())
                .filter(|dir| !dir.file_name().is_some_and(|name| name.to_string_lossy().starts_with('.') || name == "node_modules" || name == "target")),
        );
    }
    dirs.into_iter()
        .filter_map(|dir| {
            let text = std::fs::read_to_string(dir.join("package.json")).ok()?;
            let (name, script) = dev_script(&text)?;
            let name = name.unwrap_or_else(|| dir.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default());
            Some((name, dir, script))
        })
        .collect()
}

/// A package.json's name and its dev server script (`dev`, else `start`,
/// else `serve`).
fn dev_script(package_json: &str) -> Option<(Option<String>, String)> {
    let json: serde_json::Value = serde_json::from_str(package_json).ok()?;
    let scripts = json.get("scripts")?.as_object()?;
    let script = ["dev", "start", "serve"].into_iter().find(|script| scripts.contains_key(*script))?;
    let name = json.get("name").and_then(|name| name.as_str()).map(str::to_owned);
    Some((name, script.to_owned()))
}

/// The rows of `rows` whose tests `keep` admits, with the groups above them.
fn keep_cases(rows: Vec<Row>, keep: impl Fn(usize, usize) -> bool) -> Vec<Row> {
    let depth = |row: &Row| match row {
        Row::Project { depth, .. } | Row::Package { depth, .. } | Row::Module { depth, .. } | Row::Case { depth, .. } => *depth,
    };
    let mut kept: Vec<Row> = Vec::new();
    // Groups waiting for a kept test under them.
    let mut pending: Vec<Row> = Vec::new();
    for row in rows {
        match row {
            Row::Case { project, case, .. } => {
                if keep(project, case) {
                    kept.append(&mut pending);
                    kept.push(row);
                }
            }
            group => {
                let level = depth(&group);
                pending.retain(|waiting| depth(waiting) < level);
                pending.push(group);
            }
        }
    }
    kept
}

/// How a screen reader hears where a test stands, after its name.
fn state_word(state: State) -> &'static str {
    match state {
        State::NotRun => "not run yet",
        State::Queued => "waiting to run",
        State::Running => "running",
        State::Passed => "passed",
        State::Failed => "failed",
        State::Skipped => "skipped",
    }
}

/// A session card's outlined action (Restart, Stop): 23px tall, a 13px icon
/// and 12px text on a 15px line, 8px in on the left and 9px on the right.
fn card_action(id: &'static str, icon: IconName, label: &'static str, ink: Hsla, t: &Tokens) -> Stateful<Div> {
    h_flex()
        .id(id)
        .control(accesskit::Role::Button, label, t)
        .flex_none()
        .gap(px(5.))
        .h(px(23.))
        .pl(px(8.))
        .pr(px(9.))
        .rounded(px(6.))
        .border_1()
        .border_color(t.veil(0x24))
        .cursor_pointer()
        .hover(|style| style.bg(t.veil(0x0d)))
        .text_size(px(12.))
        .line_height(px(15.))
        .text_color(ink)
        .child(Icon::new(icon).size(px(13.)).text_color(ink))
        .child(label)
}

fn render_card(card: Card, t: &Tokens) -> AnyElement {
    let icon = match card.icon {
        CardIcon::Bug => Icon::new(IconName::Bug).size(px(15.)).text_color(card.tone).into_any_element(),
        CardIcon::Dot(color) => div().flex_none().size(px(8.)).rounded_full().bg(color).into_any_element(),
        CardIcon::Alert => Icon::new(IconName::TriangleAlert).size(px(13.)).text_color(card.tone).into_any_element(),
        CardIcon::Spinner => spinner(13., t.text_muted).into_any_element(),
        CardIcon::Role(role) => role_icon(role, 15., t).into_any_element(),
    };
    let has_actions = !card.actions.is_empty();
    v_flex()
        .flex_none()
        .w_full()
        .gap(px(if has_actions { 8. } else { 6. }))
        .py(px(10.))
        .px(px(12.))
        // Every row 15 tall, as the design's (57 with no actions).
        .line_height(px(15.))
        .bg(card.fill)
        .border_b_1()
        .border_color(t.veil(0x0f))
        .child(
            h_flex()
                .w_full()
                .gap(px(7.))
                .child(icon)
                .child(div().truncate().text_size(px(12.5)).font_weight(FontWeight::MEDIUM).text_color(t.text).child(card.title))
                .child(div().flex_1())
                .child(div().flex_none().text_size(px(12.)).text_color(card.tone).child(card.state)),
        )
        .children(card.line.map(|line| div().text_size(px(12.)).text_color(t.text_secondary).child(line)))
        .when(has_actions, |this| this.child(h_flex().gap(px(6.)).children(card.actions)))
        .into_any_element()
}

/// A section header row ("TASKS", "TESTS  32 passed · 2 failed").
fn section(content: Div, t: &Tokens) -> Div {
    let _ = t;
    h_flex().w_full().pt(px(14.)).px(px(14.)).pb(px(6.)).child(content.w_full())
}

pub(crate) fn section_text(label: &'static str, t: &Tokens) -> Div {
    crate::kit::section_label(label, t.text_muted)
}

/// What the page calls a debug adapter: lldb-dap and CodeLLDB are both lldb
/// to the user (the design's "lldb isn't installed").
pub(crate) fn debugger_name(adapter: dove_dap::AdapterId) -> &'static str {
    match adapter {
        dove_dap::AdapterId::LldbDap | dove_dap::AdapterId::CodeLldb => "lldb",
        other => other.short(),
    }
}

pub(crate) fn empty_icon(icon: IconName, size: f32, t: &Tokens) -> Div {
    div()
        .flex_none()
        .size(px(40.))
        .rounded(px(12.))
        .bg(t.veil(0x0f))
        .flex()
        .items_center()
        .justify_center()
        .child(Icon::new(icon).size(px(size)).text_color(t.text_secondary))
}

/// The design's purple AI button ("Set up from this project", "Fix with AI").
pub(crate) fn ai_button(id: impl Into<ElementId>, label: impl Into<SharedString>, t: &Tokens) -> Stateful<Div> {
    let purple = t.purple;
    let label: SharedString = label.into();
    h_flex()
        .id(id)
        .control(accesskit::Role::Button, label.clone(), t)
        .flex_none()
        .gap(px(5.))
        .py(px(3.))
        .pl(px(9.))
        .pr(px(10.))
        .rounded(px(6.))
        .bg(with_alpha(purple, 0x24))
        .border_1()
        .border_color(with_alpha(purple, 0x73))
        .cursor_pointer()
        .hover(move |style| style.bg(with_alpha(purple, 0x33)))
        .text_size(px(12.))
        .text_color(purple)
        .whitespace_nowrap()
        .child(Icon::new(IconName::Sparkles).size(px(13.)).text_color(purple))
        .child(label)
}

/// A thin progress bar: `fraction` of it blue.
pub(crate) fn progress_bar(fraction: f32, height: f32, t: &Tokens) -> Div {
    div()
        .w_full()
        .h(px(height))
        .rounded(px(2.))
        .bg(t.veil(0x1a))
        .child(div().h_full().rounded(px(2.)).bg(t.blue).w(relative(fraction.clamp(0., 1.))))
}

/// A test's state as its row's icon.
fn status_icon(state: State, t: &Tokens) -> AnyElement {
    let (icon, color, size) = match state {
        State::Passed => (IconName::CircleCheck, t.green, 12.),
        State::Failed => (IconName::TriangleAlert, t.red, 12.),
        State::Running => return spinner(13., t.text_secondary).into_any_element(),
        State::Queued => (IconName::CircleDashed, t.text_muted, 12.),
        State::Skipped => (IconName::CircleDashed, t.text_faint, 12.),
        State::NotRun => (IconName::Circle, t.text_faint, 12.),
    };
    div().flex_none().child(Icon::new(icon).size(px(size)).text_color(color)).into_any_element()
}

/// "2m", "40s": a running thing's age, short.
pub(crate) fn short_age(elapsed: std::time::Duration) -> String {
    let secs = elapsed.as_secs();
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        _ => format!("{}h", secs / 3600),
    }
}

/// "2 min", "40 s", "1 h": how long something ran.
pub(crate) fn long_age(elapsed: std::time::Duration) -> String {
    background::coarse(elapsed)
}

/// "Data breakpoint" from "data breakpoint".
fn sentence(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use dove_tests::tree::Summary;
    // `gpui_kit::*` brings gpui's `test` macro; keep the built-in one.
    use core::prelude::v1::test;

    #[test]
    fn dev_scripts_prefer_dev_then_start() {
        assert_eq!(dev_script(r#"{"name":"docs site","scripts":{"build":"vite build","dev":"vite"}}"#), Some((Some("docs site".into()), "dev".into())));
        assert_eq!(dev_script(r#"{"scripts":{"start":"node server.js"}}"#), Some((None, "start".into())));
        assert_eq!(dev_script(r#"{"scripts":{"build":"tsc"}}"#), None);
        assert_eq!(dev_script("not json"), None);
    }

    #[test]
    fn keeping_tests_keeps_only_their_groups() {
        let summary = Summary::default();
        let rows = vec![
            Row::Package { project: 0, package: 0, depth: 0, expanded: true, summary },
            Row::Module { project: 0, package: 0, module: 0, depth: 1, expanded: true, summary },
            Row::Case { project: 0, case: 0, depth: 2, state: State::Passed },
            Row::Case { project: 0, case: 1, depth: 2, state: State::Failed },
            Row::Module { project: 0, package: 0, module: 1, depth: 1, expanded: true, summary },
            Row::Case { project: 0, case: 2, depth: 2, state: State::Passed },
            Row::Package { project: 0, package: 1, depth: 0, expanded: true, summary },
            Row::Case { project: 0, case: 3, depth: 1, state: State::Failed },
        ];
        let kept = keep_cases(rows, |_, case| case == 1 || case == 3);
        let shape: Vec<String> = kept
            .iter()
            .map(|row| match row {
                Row::Package { package, .. } => format!("p{package}"),
                Row::Module { module, .. } => format!("m{module}"),
                Row::Case { case, .. } => format!("c{case}"),
                Row::Project { .. } => "project".into(),
            })
            .collect();
        assert_eq!(shape, ["p0", "m0", "c1", "p1", "c3"]);
    }

    #[test]
    fn ages_read_short_and_long() {
        assert_eq!(short_age(std::time::Duration::from_secs(134)), "2m");
        assert_eq!(short_age(std::time::Duration::from_secs(8)), "8s");
        assert_eq!(long_age(std::time::Duration::from_secs(125)), "2 min");
        assert_eq!(sentence("data breakpoint"), "Data breakpoint");
    }
}
