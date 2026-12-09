//! The project picker (frame "Dove IDE · Project picker open"): the top
//! bar's project chip opens it under the chip. A search field, the open
//! projects (in any window; this window's and another window's marked) and
//! the recent ones, each with what its agents need, then Open folder…,
//! Clone a repository… and New window.
//!
//! The shell's popups ([`crate::shell::popups`]) own the field, the
//! selection and the keys; this module says what the picker lists, draws
//! it, and runs what was picked on the window's [`ProjectShell`].

use std::{path::PathBuf, rc::Rc};

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{ProjectShell, clone::CloneView, model, shell_of, status::ProjectStatus};
use crate::{
    fuzzy,
    kit::{self, Tone},
    panes::home_relative,
    theme::{Tokens, tokens, with_alpha},
};

/// Key context while the picker is open (Alt+1..9 show an open project).
pub const KEY_CONTEXT: &str = "DoveProjectPicker";
/// The picker's width.
pub const WIDTH: Pixels = px(380.);

/// What picking a row does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pick {
    /// Show an open project, or open a recent one here.
    Project { root: PathBuf, open: Option<usize> },
    /// A project open in another window: that window comes to the front,
    /// showing it.
    Window(PathBuf),
    /// A project in a window of its own.
    NewWindow(PathBuf),
    /// Clone the URL typed into the field.
    Clone(String),
    OpenFolder,
    /// Clone from GitHub: its dialog.
    CloneRepository,
    /// New project: its dialog.
    NewProject,
    /// All projects: the start screen.
    StartScreen,
}

/// What a project row says on its right.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub text: String,
    /// The dot before it: needs you (yellow) or running (green).
    pub dot: Option<Tone>,
    /// Yellow text: it waits on you.
    pub needs: bool,
}

/// One project row.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub root: PathBuf,
    pub name: SharedString,
    pub path: SharedString,
    pub letter: SharedString,
    pub hue: usize,
    /// Its pill index when open in this window.
    pub open: Option<usize>,
    /// Open in another window (and not in this one).
    pub elsewhere: bool,
    /// The project this window shows.
    pub shown: bool,
    pub status: Status,
}

impl Entry {
    /// What picking the row does.
    fn pick(&self) -> Pick {
        if self.elsewhere { Pick::Window(self.root.clone()) } else { Pick::Project { root: self.root.clone(), open: self.open } }
    }
}

/// Everything the picker lists for a query.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Listing {
    pub open: Vec<Entry>,
    pub recent: Vec<Entry>,
    pub cloning: Vec<(SharedString, SharedString)>,
    /// A git URL typed into the field.
    pub clone_url: Option<String>,
}

impl Listing {
    /// What each selectable row picks, in the order the keys move through.
    pub fn picks(&self) -> Vec<Pick> {
        let mut picks: Vec<Pick> = self.clone_url.iter().map(|url| Pick::Clone(url.clone())).collect();
        picks.extend(self.open.iter().chain(&self.recent).map(Entry::pick));
        picks.extend([Pick::OpenFolder, Pick::CloneRepository, Pick::NewProject, Pick::StartScreen]);
        picks
    }
}

/// What a project row says: what its agents need first, open or not (a
/// project not opened since dove started counts the tasks dove's closing
/// left waiting on you, [`super::unopened`]), and for an open one (here or
/// in another window, `elsewhere`) the request itself when it is another
/// project's one; then a recent project when it was closed; an open one
/// how many run and how many wait for a free slot, or that it is idle.
pub fn status_text(status: &ProjectStatus, shown: bool, elsewhere: bool, opened: Option<i64>, now: i64) -> Status {
    if status.needs_you > 0 {
        let request = (!shown && status.needs_you == 1)
            .then(|| status.agents.iter().find_map(|agent| agent.approval.as_ref().map(|approval| approval.title.clone())))
            .flatten()
            .filter(|title| !title.trim().is_empty());
        let text = request.unwrap_or_else(|| match status.needs_you {
            1 => "1 needs you".into(),
            n => format!("{n} need you"),
        });
        return Status { text, dot: Some(Tone::Needs), needs: true };
    }
    if status.open.is_none() && !elsewhere {
        let text = match opened {
            Some(then) => format!("closed {}", short_ago(then, now)),
            None => "closed".into(),
        };
        return Status { text, dot: None, needs: false };
    }
    let waiting = (status.waiting > 0).then(|| format!("{} waiting", status.waiting));
    if status.running > 0 {
        let text = match waiting {
            Some(waiting) => format!("{} working · {waiting}", status.running),
            None => format!("{} working", status.running),
        };
        return Status { text, dot: Some(Tone::Good), needs: false };
    }
    if let Some(text) = waiting {
        return Status { text, dot: None, needs: false };
    }
    Status { text: "idle".into(), dot: None, needs: false }
}

/// "2d ago", "5m ago", "just now": short, as the row's right side fits.
fn short_ago(then: i64, now: i64) -> String {
    let secs = (now - then).max(0);
    match secs {
        s if s < 60 => "just now".into(),
        s if s < 3600 => format!("{}m ago", s / 60),
        s if s < 86_400 => format!("{}h ago", s / 3600),
        s if s < 14 * 86_400 => format!("{}d ago", s / 86_400),
        s if s < 60 * 86_400 => format!("{}w ago", s / (7 * 86_400)),
        s => format!("{}mo ago", s / (30 * 86_400)),
    }
}

/// `root` as the picker prints it: home as `~`, forward slashes.
fn path_label(root: &std::path::Path) -> SharedString {
    home_relative(root).replace('\\', "/").into()
}

/// What the picker lists for `query`, from the window's projects.
pub fn listing(query: &str, window: &Window, cx: &App) -> Listing {
    let Some(shell) = shell_of(window, cx) else {
        return Listing::default();
    };
    let shell = shell.read(cx);
    let shown = (!shell.dashboard_shown && !shell.projects.is_empty()).then(|| shell.set.active());
    let now = super::status::now_secs();
    let other_windows = shell.open_in_other_windows(cx);
    let entries: Vec<Entry> = shell
        .statuses
        .iter()
        .map(|status| {
            let is_shown = status.open.is_some() && status.open == shown;
            let elsewhere = status.open.is_none() && other_windows.iter().any(|root| dove_os::paths::same_path(root, &status.root));
            let opened = shell.recent.iter().find(|recent| dove_os::paths::same_path(&recent.path, &status.root)).map(|recent| recent.opened);
            Entry {
                root: status.root.clone(),
                name: status.name.clone(),
                path: path_label(&status.root),
                letter: status.name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default().into(),
                hue: status.hue,
                open: status.open,
                elsewhere,
                shown: is_shown,
                status: status_text(status, is_shown, elsewhere, opened, now),
            }
        })
        .collect();
    let cloning = shell.clones.iter().map(super::clone::CloneJob::view).map(|CloneView { name, phase, progress }| {
        (name, SharedString::from(format!("{phase} · {}%", (progress * 100.).round() as u32)))
    });
    filter(entries, query, cloning.collect())
}

/// Keep the entries matching `query` (best first while typing), split into
/// open and recent.
fn filter(entries: Vec<Entry>, query: &str, cloning: Vec<(SharedString, SharedString)>) -> Listing {
    let query = query.trim();
    let clone_url = model::is_git_url(query).then(|| model::clone_url(query));
    let ordered: Vec<Entry> = if query.is_empty() || clone_url.is_some() {
        entries
    } else {
        let keys: Vec<String> = entries.iter().map(|entry| format!("{} {}", entry.name, entry.path)).collect();
        fuzzy::rank_labeled(query, entries.iter().zip(&keys).map(|(entry, key)| (entry.name.as_ref(), key.as_str())), usize::MAX)
            .into_iter()
            .map(|hit| entries[hit.ix].clone())
            .collect()
    };
    let (open, recent) = ordered.into_iter().partition(|entry| entry.open.is_some() || entry.elsewhere);
    Listing { open, recent, cloning, clone_url }
}

/// Run `pick` on the window's projects.
pub fn run(pick: Pick, window: &mut Window, cx: &mut App) {
    let Some(shell) = shell_of(window, cx) else {
        return;
    };
    shell.update(cx, |shell: &mut ProjectShell, cx| match pick {
        Pick::Project { open: Some(ix), .. } => shell.activate(ix, window, cx),
        Pick::Project { root, open: None } => shell.open(root, window, cx),
        Pick::Window(root) => shell.show_elsewhere(root, window, cx),
        Pick::NewWindow(root) => shell.open_in_new_window(root, window, cx),
        Pick::Clone(url) => shell.show_clone(Some(url), window, cx),
        Pick::OpenFolder => shell.pick_folder(window, cx),
        Pick::CloneRepository => shell.show_clone(None, window, cx),
        Pick::NewProject => shell.show_new_project(window, cx),
        Pick::StartScreen => shell.show_start(window, cx),
    });
}

/// Draw the picker. `field` is the search input; `selected` indexes
/// [`Listing::picks`]; `on_pick` runs a row, `on_hover` moves the selection.
pub fn render(
    listing: &Listing,
    field: AnyElement,
    selected: usize,
    on_pick: Rc<dyn Fn(Pick, &mut Window, &mut App)>,
    on_hover: Rc<dyn Fn(usize, &mut Window, &mut App)>,
    cx: &App,
) -> Div {
    let t = tokens(cx);
    let mut slot = 0usize;
    let mut next = || {
        slot += 1;
        slot - 1
    };
    let mut body = div()
        .flex()
        .flex_col()
        .w(WIDTH)
        .p(px(6.))
        .gap(px(2.))
        .bg(t.raised_bg)
        .border_1()
        .border_color(t.veil(0x1f))
        .rounded(px(12.))
        .shadow(vec![Tokens::drop_shadow(&t, 16., 40., 0xb0)])
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(7.))
                .h(px(32.))
                .px(px(10.))
                .rounded(px(7.))
                .bg(t.input_bg)
                .border_1()
                .border_color(t.veil(0x1a))
                .child(Icon::new(IconName::Search).size(px(14.)).text_color(t.text_muted))
                .child(div().flex_1().min_w_0().child(field)),
        );
    if let Some(url) = &listing.clone_url {
        let ix = next();
        body = body.child(item_row(
            ix,
            super::ui::mark(super::ui::GITHUB_MARK, 14., t.text_secondary).into_any_element(),
            format!("Clone {}", model::repo_name(url).unwrap_or_else(|| url.clone())),
            None,
            ix == selected,
            Pick::Clone(url.clone()),
            &on_pick,
            &on_hover,
            &t,
        ));
    }
    if !listing.open.is_empty() || !listing.cloning.is_empty() {
        body = body.child(label("Open now", &t));
        for entry in &listing.open {
            let ix = next();
            body = body.child(project_row(ix, entry, ix == selected, &on_pick, &on_hover, &t));
        }
        for (name, phase) in &listing.cloning {
            body = body.child(cloning_row(name.clone(), phase.clone(), &t));
        }
    }
    if !listing.recent.is_empty() {
        body = body.child(label("Recent", &t));
        for entry in &listing.recent {
            let ix = next();
            body = body.child(project_row(ix, entry, ix == selected, &on_pick, &on_hover, &t));
        }
    }
    body = body.child(div().flex_none().py(px(4.)).px(px(6.)).child(div().h(px(1.)).bg(t.veil(0x14))));
    let open_folder = next();
    let clone = next();
    let new_project = next();
    let start = next();
    body.child(item_row(
        open_folder,
        Icon::new(IconName::FolderOpen).size(px(14.)).text_color(t.text_secondary).into_any_element(),
        "Open a folder…".into(),
        Some(kit::keys(concat!(crate::actions::secondary_name!(), " O"), None, &t).into_any_element()),
        open_folder == selected,
        Pick::OpenFolder,
        &on_pick,
        &on_hover,
        &t,
    ))
    .child(item_row(
        clone,
        super::ui::mark(super::ui::GITHUB_MARK, 14., t.text_secondary).into_any_element(),
        "Clone from GitHub…".into(),
        None,
        clone == selected,
        Pick::CloneRepository,
        &on_pick,
        &on_hover,
        &t,
    ))
    .child(item_row(
        new_project,
        Icon::new(IconName::Plus).size(px(15.)).text_color(t.text_secondary).into_any_element(),
        "New project…".into(),
        None,
        new_project == selected,
        Pick::NewProject,
        &on_pick,
        &on_hover,
        &t,
    ))
    .child(item_row(
        start,
        Icon::new(IconName::LayoutGrid).size(px(19.)).text_color(t.text_secondary).into_any_element(),
        "All projects".into(),
        Some(div().text_size(px(11.5)).text_color(t.text_muted).child("the start screen").into_any_element()),
        start == selected,
        Pick::StartScreen,
        &on_pick,
        &on_hover,
        &t,
    ))
}

fn label(text: &'static str, t: &Tokens) -> Div {
    div().flex().flex_none().items_center().pt(px(8.)).pb(px(3.)).px(px(9.)).child(kit::section_label(text, t.text_muted))
}

fn project_row(
    ix: usize,
    entry: &Entry,
    selected: bool,
    on_pick: &Rc<dyn Fn(Pick, &mut Window, &mut App)>,
    on_hover: &Rc<dyn Fn(usize, &mut Window, &mut App)>,
    t: &Tokens,
) -> Stateful<Div> {
    let pick = entry.pick();
    let (on_click, on_move) = (on_pick.clone(), on_hover.clone());
    let new_window = on_pick.clone();
    let root = entry.root.clone();
    let color = t.avatars[entry.hue % t.avatars.len().max(1)];
    div()
        .id(("project-picker-row", ix))
        .flex()
        .flex_none()
        .items_center()
        .gap(px(9.))
        .py(px(7.))
        .px(px(9.))
        .rounded(px(7.))
        .cursor_pointer()
        .when(entry.shown, |this| this.bg(with_alpha(t.blue, 0x33)))
        .when(selected && !entry.shown, |this| this.bg(t.veil(0x12)))
        .on_mouse_move(move |_, window, cx| on_move(ix, window, cx))
        .on_click(move |_, window, cx| on_click(pick.clone(), window, cx))
        .child(kit::avatar(entry.letter.clone(), color, 28.).rounded(px(7.)).text_size(px(12.5)))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(1.))
                .min_w_0()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .truncate()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.text)
                                .child(entry.name.clone()),
                        )
                        .when(entry.shown, |this| {
                            this.child(div().flex_none().text_size(px(11.)).text_color(t.blue).child("this window"))
                        })
                        .when(entry.elsewhere, |this| {
                            this.child(div().flex_none().text_size(px(11.)).text_color(t.text_muted).child("in another window"))
                        }),
                )
                .child(div().truncate().text_size(px(11.)).text_color(t.text_muted).child(entry.path.clone())),
        )
        .child(div().flex_1())
        .when(selected && !entry.shown && !entry.elsewhere, |this| {
            this.child(
                div()
                    .id(("project-picker-new-window", ix))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(5.))
                    .pt(px(3.))
                    .pb(px(3.))
                    .pl(px(6.))
                    .pr(px(7.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(t.veil(0x24))
                    .text_size(px(11.5))
                    .text_color(t.text)
                    .hover(|this| this.bg(t.veil(0x0d)))
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        new_window(Pick::NewWindow(root.clone()), window, cx)
                    })
                    .child(Icon::new(IconName::ExternalLink).size(px(13.)).text_color(t.text))
                    .child("New window"),
            )
        })
        .child(
            // Cut to fit: a long request (a whole command) leaves the
            // project's name and path their room.
            div()
                .flex()
                .min_w_0()
                .max_w(relative(0.5))
                .items_center()
                .gap(px(5.))
                .text_size(px(11.5))
                .text_color(match entry.status.dot {
                    _ if entry.status.needs => t.yellow,
                    Some(Tone::Good) => t.green,
                    _ => t.text_muted,
                })
                .map(|this| match entry.status.dot {
                    Some(tone) => this.child(kit::dot(tone.color(t))),
                    None if entry.open.is_none() && !entry.elsewhere => this.child(kit::dot(t.text_faint)),
                    None => this,
                })
                .child(div().min_w_0().truncate().child(entry.status.text.clone())),
        )
}

fn cloning_row(name: SharedString, phase: SharedString, t: &Tokens) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(10.))
        .py(px(7.))
        .pl(px(8.))
        .pr(px(10.))
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(px(22.))
                .rounded(px(6.))
                .bg(t.veil(0x14))
                .child(kit::spinner(13., t.text_muted)),
        )
        .child(div().flex_1().min_w_0().truncate().text_size(px(13.)).font_weight(FontWeight::MEDIUM).child(name))
        .child(div().flex_none().text_size(px(12.)).text_color(t.text_muted).child(phase))
}

#[allow(clippy::too_many_arguments)] // One row's look and what it runs; a struct for it would only be read here.
fn item_row(
    ix: usize,
    icon: AnyElement,
    text: String,
    right: Option<AnyElement>,
    selected: bool,
    pick: Pick,
    on_pick: &Rc<dyn Fn(Pick, &mut Window, &mut App)>,
    on_hover: &Rc<dyn Fn(usize, &mut Window, &mut App)>,
    t: &Tokens,
) -> Stateful<Div> {
    let (on_click, on_move) = (on_pick.clone(), on_hover.clone());
    div()
        .id(("project-picker-item", ix))
        .flex()
        .flex_none()
        .items_center()
        .gap(px(8.))
        .py(px(6.))
        .px(px(9.))
        .rounded(px(6.))
        .cursor_pointer()
        .when(selected, |this| this.bg(t.veil(0x17)))
        .on_mouse_move(move |_, window, cx| on_move(ix, window, cx))
        .on_click(move |_, window, cx| on_click(pick.clone(), window, cx))
        .child(div().flex().flex_none().w(px(19.)).justify_center().child(icon))
        .child(div().flex_1().min_w_0().truncate().text_size(px(12.5)).text_color(t.text).child(text))
        .children(right)
}

#[cfg(test)]
mod tests {
    use super::*;
    // Not gpui's `test` (the glob brings it): the standard one.
    use std::prelude::rust_2024::test;
    use crate::projects::status::ProjectStatus;

    fn status(open: Option<usize>, needs_you: usize, running: usize) -> ProjectStatus {
        ProjectStatus {
            root: PathBuf::from("/code/x"),
            name: "x".into(),
            initials: "X".into(),
            hue: 0,
            open,
            branch: None,
            dirty: None,
            agents: Vec::new(),
            needs_you,
            running,
            waiting: 0,
            unseen: 0,
            cost: 0.,
            cost_today: 0.,
            progress: None,
            build: None,
            tests: None,
            events: Vec::new(),
            has_layout: false,
            last_change: None,
        }
    }

    #[test]
    fn a_row_says_what_waits_then_what_runs_then_idle() {
        let needs = status_text(&status(Some(0), 1, 2), true, false, None, 0);
        assert_eq!((needs.text.as_str(), needs.dot, needs.needs), ("1 needs you", Some(Tone::Needs), true));
        assert_eq!(status_text(&status(Some(1), 3, 0), false, false, None, 0).text, "3 need you");
        let running = status_text(&status(Some(1), 0, 2), false, false, None, 0);
        assert_eq!((running.text.as_str(), running.dot), ("2 working", Some(Tone::Good)));
        assert_eq!(status_text(&status(Some(1), 0, 0), false, false, None, 0).text, "idle");
        let waiting = ProjectStatus { waiting: 1, ..status(Some(1), 0, 0) };
        assert_eq!(status_text(&waiting, false, false, None, 0).text, "1 waiting", "a task waiting for a free slot isn't idle");
        let both = ProjectStatus { waiting: 3, ..status(Some(1), 0, 2) };
        assert_eq!(status_text(&both, false, false, None, 0).text, "2 working · 3 waiting");
    }

    #[test]
    fn a_recent_project_says_when_it_was_closed() {
        let now = 1_000_000;
        assert_eq!(status_text(&status(None, 0, 0), false, false, Some(now - 2 * 86_400 - 30), now).text, "closed 2d ago");
        assert_eq!(status_text(&status(None, 0, 0), false, false, Some(now - 300), now).text, "closed 5m ago");
    }

    /// After a relaunch, a project not opened yet whose task dove's closing
    /// cut off says so, not when it was closed.
    #[test]
    fn a_recent_project_with_a_task_waiting_on_you_says_so() {
        let now = 1_000_000;
        let row = status_text(&status(None, 1, 0), false, false, Some(now - 120), now);
        assert_eq!((row.text.as_str(), row.needs), ("1 needs you", true));
    }

    #[test]
    fn a_project_open_in_another_window_reads_as_open() {
        let now = 1_000_000;
        assert_eq!(status_text(&status(None, 0, 0), false, true, Some(now - 60), now).text, "idle");
        assert_eq!(status_text(&status(None, 0, 2), false, true, Some(now - 60), now).text, "2 working");
    }

    fn entry(name: &str, open: Option<usize>) -> Entry {
        Entry {
            root: PathBuf::from(format!("/code/{name}")),
            name: name.to_string().into(),
            path: format!("~/code/{name}").into(),
            letter: "X".into(),
            hue: 0,
            open,
            elsewhere: false,
            shown: false,
            status: Status { text: "idle".into(), dot: None, needs: false },
        }
    }

    #[test]
    fn typing_narrows_both_groups_and_a_url_offers_its_clone() {
        let entries = vec![entry("dove", Some(0)), entry("blog", Some(1)), entry("aracari", None)];
        let listing = filter(entries.clone(), "", Vec::new());
        assert_eq!((listing.open.len(), listing.recent.len()), (2, 1));
        // Clone, the projects, then the four items.
        assert_eq!(listing.picks().len(), 7);
        let listing = filter(entries.clone(), "ara", Vec::new());
        assert!(listing.open.is_empty());
        assert_eq!(listing.recent[0].name.as_ref(), "aracari");
        let listing = filter(entries, "https://github.com/doveide/dove.git", Vec::new());
        assert!(matches!(listing.picks()[0], Pick::Clone(_)));
        assert_eq!(listing.open.len(), 2);
    }

    #[test]
    fn a_project_open_in_another_window_is_open_now_and_brings_its_window() {
        let there = Entry { elsewhere: true, ..entry("there", None) };
        let listing = filter(vec![entry("dove", Some(0)), there, entry("aracari", None)], "", Vec::new());
        let open: Vec<&str> = listing.open.iter().map(|entry| entry.name.as_ref()).collect();
        assert_eq!(open, ["dove", "there"]);
        assert_eq!(listing.recent.len(), 1);
        let picks = listing.picks();
        assert_eq!(picks[0], Pick::Project { root: PathBuf::from("/code/dove"), open: Some(0) });
        assert_eq!(picks[1], Pick::Window(PathBuf::from("/code/there")));
        assert_eq!(picks[2], Pick::Project { root: PathBuf::from("/code/aracari"), open: None });
    }
}
