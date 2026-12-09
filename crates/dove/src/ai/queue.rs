//! Settings › Agents › Tasks at once: a task whose prompt would make more
//! tasks work at once than the setting allows waits in Working, its prompt
//! held here, and starts when one of the working tasks finishes, oldest
//! first. That is a new task's first prompt, a finished task's follow-up
//! and a Resume alike. The held new tasks are kept on disk as they change,
//! so a quit or a crash doesn't lose them: each comes back waiting, in its
//! order, when its project opens again.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use dove_agents::{AgentInfo, Attachment, FlowChoice};
use gpui_kit::*;
use serde::{Deserialize, Serialize};

use super::ids;
use crate::{
    agents::{AgentSession, AgentStore},
    settings::store,
    tasks::Permission,
};

/// How often waiting tasks look for a free place.
const POLL: Duration = Duration::from_secs(1);

struct Queued {
    session: WeakEntity<AgentSession>,
    prompt: String,
    attachments: Vec<Attachment>,
    /// It goes on from where dove's closing cut it off (Resume) rather than
    /// taking `prompt`.
    resume: bool,
    /// What brings it back after a quit; `None` for a flow's Test run, a
    /// follow-up or a Resume, which aren't kept (their chat is).
    kept: Option<Kept>,
    /// Kept from before dove closed, with Resume interrupted tasks off: it
    /// waits for you to start it (Start), not for a free slot.
    parked: bool,
}

#[derive(Default)]
struct Waiting {
    list: Vec<Queued>,
    poll: Option<Task<()>>,
    /// Held tasks an earlier dove kept, not back yet: each comes back
    /// when its project opens.
    saved: Vec<Kept>,
    /// `saved` was read from disk.
    loaded: bool,
    /// Projects that opened, whose saved tasks come back once agents can
    /// start.
    wanted: Vec<PathBuf>,
    restoring: Option<Task<()>>,
}

impl Global for Waiting {}

/// A held task as it is kept across a quit: enough to start it again.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Kept {
    /// The project it belongs to.
    project: PathBuf,
    /// Where it works: the project's folder, or its task worktree (on a
    /// branch of its own).
    cwd: PathBuf,
    prompt: String,
    #[serde(default)]
    attachments: Vec<PathBuf>,
    #[serde(default)]
    always_allow: bool,
    /// `provider/id`.
    #[serde(default)]
    model: Option<String>,
    /// `None`: the flow the project resolves to.
    #[serde(default)]
    flow: Option<KeptFlow>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
enum KeptFlow {
    Builtin,
    Saved { id: String },
    File { path: PathBuf },
}

impl KeptFlow {
    /// `None` for a Test run, which isn't kept.
    fn of(flow: &FlowChoice) -> Option<Self> {
        match flow {
            FlowChoice::Builtin => Some(KeptFlow::Builtin),
            FlowChoice::Saved(id) => Some(KeptFlow::Saved { id: id.to_string() }),
            FlowChoice::File(path) => Some(KeptFlow::File { path: path.clone() }),
            FlowChoice::TestRun { .. } => None,
        }
    }

    fn choice(&self) -> FlowChoice {
        match self {
            KeptFlow::Builtin => FlowChoice::Builtin,
            KeptFlow::Saved { id } => FlowChoice::Saved(id.as_str().into()),
            KeptFlow::File { path } => FlowChoice::File(path.clone()),
        }
    }
}

/// Where the held tasks are kept; none in tests, which never touch dove's
/// data.
fn file() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    Some(dove_home::data_local_dir().unwrap_or_else(std::env::temp_dir).join("dove").join("waiting-tasks.json"))
}

/// The tasks kept in `path`, oldest first; none when there is no file or
/// it can't be read.
fn read(path: &Path) -> Vec<Kept> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    serde_json::from_str(&text).unwrap_or_else(|error| {
        log::warn!("can't read the waiting tasks in {}: {error}", path.display());
        Vec::new()
    })
}

/// Keep `tasks` in `path`; with none, the file goes.
fn write(path: &Path, tasks: &[Kept]) -> anyhow::Result<()> {
    if tasks.is_empty() {
        return match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        };
    }
    crate::settings::write_json(path, &tasks)
}

/// Read what an earlier dove kept, once.
pub fn load(cx: &mut App) {
    let waiting = cx.default_global::<Waiting>();
    if !std::mem::replace(&mut waiting.loaded, true) {
        waiting.saved = file().map(|path| read(&path)).unwrap_or_default();
    }
}

/// The projects of the held tasks an earlier dove kept that aren't back
/// yet and will wait for you to start them (Resume interrupted tasks off),
/// one per task: what needs you in projects not opened yet. Empty until
/// [`load`] ran.
pub fn parked_projects(cx: &App) -> Vec<&Path> {
    let Some(waiting) = cx.try_global::<Waiting>() else { return Vec::new() };
    if !parked_on_return(super::resumes_interrupted()) {
        return Vec::new();
    }
    waiting.saved.iter().map(|kept| kept.project.as_path()).collect()
}

/// Every held task as it is kept: those not back yet, then those waiting
/// now, each in its order.
fn kept(cx: &App) -> Vec<Kept> {
    let Some(waiting) = cx.try_global::<Waiting>() else { return Vec::new() };
    let now = waiting.list.iter().filter(|queued| queued.session.upgrade().is_some()).filter_map(|queued| queued.kept.clone());
    waiting.saved.iter().cloned().chain(now).collect()
}

/// Keep the held tasks on disk as they are now.
fn save(cx: &mut App) {
    load(cx);
    let Some(path) = file() else { return };
    if let Err(error) = write(&path, &kept(cx)) {
        log::warn!("can't keep the waiting tasks: {error:#}");
    }
}

/// What brings `session` back after a quit, holding `prompt`. Its project:
/// `project` when known, else the open project it works in.
fn kept_of(session: &Entity<AgentSession>, prompt: &str, attachments: &[Attachment], project: Option<PathBuf>, cx: &App) -> Option<Kept> {
    let s = session.read(cx);
    let flow = match s.flow_choice() {
        Some(flow) => Some(KeptFlow::of(flow)?),
        None => None,
    };
    let cwd = s.cwd().to_path_buf();
    let project = project.unwrap_or_else(|| {
        crate::projects::open_roots(cx)
            .into_iter()
            .filter(|root| crate::tasks::in_project(root)(&cwd))
            .max_by_key(|root| root.as_os_str().len())
            .unwrap_or_else(|| cwd.clone())
    });
    Some(Kept {
        project,
        cwd,
        prompt: prompt.to_owned(),
        attachments: attachments.iter().map(|attachment| attachment.path.clone()).collect(),
        always_allow: crate::tasks::permission(session, cx) == Permission::AlwaysAllow,
        model: s.models().0.as_deref().map(str::to_owned),
        flow,
    })
}

/// How many tasks may work at once.
pub fn limit() -> usize {
    store::get::<u32>(ids::TASKS_AT_ONCE, None).max(1) as usize
}

/// Tasks working now, every project's.
fn working(cx: &App) -> usize {
    AgentStore::read_global(cx).sessions().iter().filter(|session| session.read(cx).is_working() || session.read(cx).is_busy()).count()
}

/// Whether a task may start now: fewer than `limit` work and none waits
/// before it.
fn may_start(working: usize, limit: usize, waiting: usize) -> bool {
    waiting == 0 && working < limit
}

/// The tasks waiting for a free slot (not those waiting for you).
fn slots_waited_for(cx: &App) -> usize {
    cx.try_global::<Waiting>().map_or(0, |waiting| waiting.list.iter().filter(|queued| !queued.parked).count())
}

/// Whether `session` may take its next prompt now: it is at work already
/// (it adds no task), or [`may_start`].
fn room_for(session: &Entity<AgentSession>, cx: &App) -> bool {
    let s = session.read(cx);
    s.is_working() || s.is_busy() || may_start(working(cx), limit(), slots_waited_for(cx))
}

/// Give `session` its first prompt now, or hold it until a task finishes.
pub fn prompt_or_wait(session: &Entity<AgentSession>, prompt: String, attachments: Vec<Attachment>, cx: &mut App) {
    // A task waiting for you to start it is no task before this one.
    if may_start(working(cx), limit(), slots_waited_for(cx)) {
        // Past the budget, it waits before its first request.
        crate::tasks::budget::hold_new(session, cx);
        session.update(cx, |session, cx| session.prompt(prompt, attachments, cx));
        return;
    }
    hold(session, prompt, attachments, None, false, cx);
}

/// Send a task its next prompt (a follow-up, Resume after a stop, Try
/// again): now when it is at work or Tasks at once has room, else it waits
/// in Working as a new task does.
pub fn send_or_wait(session: &Entity<AgentSession>, prompt: String, attachments: Vec<Attachment>, cx: &mut App) {
    if room_for(session, cx) {
        session.update(cx, |session, cx| session.prompt(prompt, attachments, cx));
        return;
    }
    push(Queued { session: session.downgrade(), prompt, attachments, resume: false, kept: None, parked: false }, cx);
}

/// What a task waiting to go on from where dove's closing cut it off shows
/// as its prompt.
pub const RESUME_PROMPT: &str = "Go on from where dove's closing stopped it";

/// Resume a task dove's closing cut off (also one whose chat is reopening):
/// now when Tasks at once has room, else once a task finishes.
pub fn resume_or_wait(session: &Entity<AgentSession>, cx: &mut App) {
    if room_for(session, cx) {
        session.update(cx, |session, cx| session.resume_once_reopened(cx));
        return;
    }
    push(Queued { session: session.downgrade(), prompt: RESUME_PROMPT.into(), attachments: Vec::new(), resume: true, kept: None, parked: false }, cx);
}

/// Hold `session` with `prompt` at the end of the wait; `parked`, until
/// you start it.
fn hold(session: &Entity<AgentSession>, prompt: String, attachments: Vec<Attachment>, project: Option<PathBuf>, parked: bool, cx: &mut App) {
    let kept = kept_of(session, &prompt, &attachments, project, cx);
    push(Queued { session: session.downgrade(), prompt, attachments, resume: false, kept, parked }, cx);
}

/// Put `queued` at the end of the wait.
fn push(queued: Queued, cx: &mut App) {
    let parked = queued.parked;
    cx.default_global::<Waiting>().list.push(queued);
    if !parked {
        poll(cx);
    }
    save(cx);
    cx.refresh_windows();
}

/// Look for a free place every [`POLL`] until no task waits for one.
fn poll(cx: &mut App) {
    if cx.default_global::<Waiting>().poll.is_some() {
        return;
    }
    let poll = cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(POLL).await;
            let done = cx.update(drain);
            if done {
                break;
            }
        }
    });
    cx.default_global::<Waiting>().poll = Some(poll);
}

/// Which of the held tasks (`parked` each) starts next: the first that
/// waits for a slot, not for you.
fn next(parked: impl IntoIterator<Item = bool>) -> Option<usize> {
    parked.into_iter().position(|parked| !parked)
}

/// Start waiting tasks while there is room; `true` once none waits for a
/// slot.
fn drain(cx: &mut App) -> bool {
    loop {
        let Some(waiting) = cx.try_global::<Waiting>() else { return true };
        let Some(at) = next(waiting.list.iter().map(|queued| queued.parked)) else {
            cx.default_global::<Waiting>().poll = None;
            return true;
        };
        if working(cx) >= limit() {
            return false;
        }
        let queued = cx.default_global::<Waiting>().list.remove(at);
        save(cx);
        if let Some(session) = queued.session.upgrade() {
            crate::tasks::budget::hold_new(&session, cx);
            if queued.resume {
                session.update(cx, |session, cx| session.resume_once_reopened(cx));
            } else {
                session.update(cx, |session, cx| session.prompt(queued.prompt, queued.attachments, cx));
            }
            cx.refresh_windows();
        }
    }
}

/// Start: the task kept from before dove closed waits for a free slot now,
/// in its place, and starts as soon as there is one.
pub fn start_now(session: &Entity<AgentSession>, cx: &mut App) {
    let id = session.entity_id();
    let Some(queued) = cx.default_global::<Waiting>().list.iter_mut().find(|queued| queued.session.entity_id() == id && queued.parked) else { return };
    queued.parked = false;
    poll(cx);
    cx.refresh_windows();
}

/// The project at `root` opened: the tasks an earlier dove kept waiting
/// for it come back, waiting again in their order, once agents can start.
pub fn restore(root: &Path, cx: &mut App) {
    load(cx);
    let waiting = cx.default_global::<Waiting>();
    if !waiting.saved.iter().any(|kept| dove_os::paths::same_path(&kept.project, root)) {
        return;
    }
    waiting.wanted.push(root.to_path_buf());
    if !bring_back(cx) && cx.default_global::<Waiting>().restoring.is_none() {
        let restoring = cx.spawn(async move |cx| {
            loop {
                cx.background_executor().timer(POLL).await;
                if cx.update(bring_back) {
                    break;
                }
            }
        });
        cx.default_global::<Waiting>().restoring = Some(restoring);
    }
}

/// `saved` split into the tasks of the projects `wanted` and the others,
/// each in its order.
fn split_wanted(saved: Vec<Kept>, wanted: &[PathBuf]) -> (Vec<Kept>, Vec<Kept>) {
    saved.into_iter().partition(|kept| wanted.iter().any(|root| dove_os::paths::same_path(root, &kept.project)))
}

/// Whether a task back from a quit waits for you (Start) rather than for a
/// free slot: as tasks dove's closing cut off, it goes on by itself only
/// with Resume interrupted tasks on (`resumes`).
fn parked_on_return(resumes: bool) -> bool {
    !resumes
}

/// Start again the saved tasks of the projects that opened, each held:
/// `false` while agents can't start yet.
fn bring_back(cx: &mut App) -> bool {
    let Some(info) = AgentStore::read_global(cx).startable().cloned() else { return false };
    let parked = parked_on_return(super::resumes_interrupted());
    let waiting = cx.default_global::<Waiting>();
    let wanted = std::mem::take(&mut waiting.wanted);
    let (now, later) = split_wanted(std::mem::take(&mut waiting.saved), &wanted);
    waiting.saved = later;
    waiting.restoring = None;
    for kept in now {
        start_kept(&info, kept, parked, cx);
    }
    true
}

/// Start `kept`'s task as it was, holding its prompt (`parked`: until you
/// start it). Its worktree gone, it works in its project's folder.
fn start_kept(info: &AgentInfo, kept: Kept, parked: bool, cx: &mut App) {
    let cwd = if kept.cwd.is_dir() { kept.cwd } else { kept.project.clone() };
    let flow = kept.flow.as_ref().map(KeptFlow::choice);
    let session = AgentStore::global(cx).update(cx, |store, cx| match flow {
        Some(flow) => store.start_with_flow(info, cwd, flow, cx),
        None => store.start(info, cwd, cx),
    });
    crate::tasks::set_permission(&session, if kept.always_allow { Permission::AlwaysAllow } else { Permission::Ask }, cx);
    if let Some(model) = kept.model {
        session.update(cx, |session, cx| session.set_model(model.into(), cx));
    }
    let attachments = kept.attachments.into_iter().map(Attachment::from_path).collect();
    hold(&session, kept.prompt, attachments, Some(kept.project), parked, cx);
}

/// The tasks waiting for a free slot that a quit keeps, in their order: new
/// tasks (a follow-up's or a Resume's chat stays as it was).
pub fn held_sessions(cx: &App) -> Vec<Entity<AgentSession>> {
    cx.try_global::<Waiting>()
        .map(|waiting| waiting.list.iter().filter(|queued| queued.kept.is_some()).filter_map(|queued| queued.session.upgrade()).collect())
        .unwrap_or_default()
}

/// The prompt `session` waits to start with, while it waits.
pub fn waiting_prompt(session: &Entity<AgentSession>, cx: &App) -> Option<String> {
    let id = session.entity_id();
    cx.try_global::<Waiting>()?.list.iter().find(|queued| queued.session.entity_id() == id).map(|queued| queued.prompt.clone())
}

/// Take task `session` out of the wait (it was stopped or undone): its
/// prompt is never sent.
pub fn forget(session: EntityId, cx: &mut App) {
    let Some(waiting) = cx.try_global::<Waiting>() else { return };
    if !waiting.list.iter().any(|queued| queued.session.entity_id() == session) {
        return;
    }
    cx.default_global::<Waiting>().list.retain(|queued| queued.session.entity_id() != session);
    save(cx);
    cx.refresh_windows();
}

/// What a held task's card and row say: "Waiting for a free slot · 1 task
/// at once".
pub fn waiting_label() -> String {
    match limit() {
        1 => "Waiting for a free slot · 1 task at once".to_string(),
        n => format!("Waiting for a free slot · {n} tasks at once"),
    }
}

/// What `session`'s card and row say while it is held: [`waiting_label`],
/// or, kept from before dove closed, that it waits for you.
pub fn label_of(session: &Entity<AgentSession>, cx: &App) -> String {
    if parked(session, cx) { PARKED.to_string() } else { waiting_label() }
}

/// A task kept from before dove closed, waiting for Start.
const PARKED: &str = "Kept from before dove closed · Start sends its prompt";

/// Whether `session` waits for you to start it.
pub fn parked(session: &Entity<AgentSession>, cx: &App) -> bool {
    let id = session.entity_id();
    cx.try_global::<Waiting>().is_some_and(|waiting| waiting.list.iter().any(|queued| queued.session.entity_id() == id && queued.parked))
}

/// A task held by Tasks at once, as its chat shows it until it starts.
#[derive(Clone, Debug, PartialEq)]
pub struct Held {
    /// The prompt it starts with.
    pub prompt: String,
    /// Why it waits: "5 tasks at once; 5 are working", or for a task kept
    /// from before dove closed, that it waits for you.
    pub reason: String,
    /// It waits for you to start it.
    pub parked: bool,
}

/// `session`'s wait, while it waits for a free slot or for you.
pub fn held(session: &Entity<AgentSession>, cx: &App) -> Option<Held> {
    let prompt = waiting_prompt(session, cx)?;
    if parked(session, cx) {
        return Some(Held { prompt, reason: "It was waiting for a free slot when dove closed. It waits for you now".into(), parked: true });
    }
    Some(Held { prompt, reason: reason(limit(), working(cx)), parked: false })
}

/// "5 tasks at once; 5 are working", "1 task at once; 1 is working".
fn reason(limit: usize, working: usize) -> String {
    let at_once = if limit == 1 { "1 task at once".to_string() } else { format!("{limit} tasks at once") };
    let are = if working == 1 { "is" } else { "are" };
    format!("{at_once}; {working} {are} working")
}

/// How many of the tasks `keep` picks wait for a free slot (not those
/// waiting for you to start them: they need you).
pub fn waiting_count(cx: &App, keep: impl Fn(&AgentSession) -> bool) -> usize {
    let Some(waiting) = cx.try_global::<Waiting>() else { return 0 };
    waiting.list.iter().filter(|queued| !queued.parked).filter_map(|queued| queued.session.upgrade()).filter(|session| keep(session.read(cx))).count()
}

#[cfg(test)]
mod tests {
    use std::prelude::rust_2024::test;

    use super::*;

    #[test]
    fn a_task_waits_while_the_limit_works_or_another_waits() {
        assert!(may_start(4, 5, 0));
        assert!(!may_start(5, 5, 0), "five work: the sixth waits");
        assert!(!may_start(2, 5, 1), "one waits already: it goes first");
    }

    #[test]
    fn a_task_stopped_while_it_waits_leaves_the_wait() {
        let cx = gpui_test::TestAppContext::single();
        cx.update(|cx| {
            let session = cx.new(|_| crate::agents::tests::session());
            let queued = Queued { session: session.downgrade(), prompt: "fix the gutter".into(), attachments: Vec::new(), resume: false, kept: None, parked: false };
            cx.default_global::<Waiting>().list.push(queued);
            assert_eq!(waiting_prompt(&session, cx).as_deref(), Some("fix the gutter"));
            session.update(cx, |session, cx| session.cancel(cx));
            assert_eq!(waiting_prompt(&session, cx), None, "Stop takes it out of the wait: its prompt is never sent");
        });
    }

    #[test]
    fn a_held_task_shows_its_prompt_and_why_it_waits() {
        assert_eq!(reason(5, 5), "5 tasks at once; 5 are working");
        assert_eq!(reason(1, 1), "1 task at once; 1 is working");
        let cx = gpui_test::TestAppContext::single();
        cx.update(|cx| {
            crate::agents::tests::install_store(cx);
            let (held_one, other) = (cx.new(|_| crate::agents::tests::session()), cx.new(|_| crate::agents::tests::session()));
            assert_eq!(held(&held_one, cx), None, "a task that started waits for nothing");
            let queued = Queued { session: held_one.downgrade(), prompt: "fix the gutter\nin the diff".into(), attachments: Vec::new(), resume: false, kept: None, parked: false };
            cx.default_global::<Waiting>().list.push(queued);
            let shown = held(&held_one, cx).expect("it waits");
            assert_eq!(shown.prompt, "fix the gutter\nin the diff");
            assert_eq!(shown.reason, reason(limit(), 0));
            assert_eq!(crate::tasks::title_of(&held_one, cx).as_ref(), "fix the gutter", "titled from its prompt, not the agent's name");
            assert_eq!(held(&other, cx), None);
            assert_eq!(waiting_count(cx, |_| true), 1);
            assert_eq!(waiting_count(cx, |_| false), 0);
        });
    }

    /// A follow-up or a Resume that would go past Tasks at once waits in
    /// line as a new task does; a quit keeps only the new task (the others'
    /// chats are kept).
    #[test]
    fn a_follow_up_or_resume_waits_its_turn_and_isnt_kept() {
        let cx = gpui_test::TestAppContext::single();
        cx.update(|cx| {
            crate::agents::tests::install_store(cx);
            let new = |cx: &mut App| cx.new(|_| crate::agents::tests::session());
            let (first, done, cut_off) = (new(cx), new(cx), new(cx));
            hold(&first, "a new task".into(), Vec::new(), None, false, cx);
            send_or_wait(&done, "and run the tests".into(), Vec::new(), cx);
            resume_or_wait(&cut_off, cx);
            assert_eq!(waiting_prompt(&done, cx).as_deref(), Some("and run the tests"), "one waits already: the follow-up waits behind it");
            assert_eq!(waiting_prompt(&cut_off, cx).as_deref(), Some(RESUME_PROMPT));
            assert_eq!(waiting_count(cx, |_| true), 3);
            let kept: Vec<EntityId> = held_sessions(cx).iter().map(Entity::entity_id).collect();
            assert_eq!(kept, [first.entity_id()]);
        });
    }

    fn kept(project: &str, cwd: &str, prompt: &str, flow: Option<KeptFlow>) -> Kept {
        Kept {
            project: project.into(),
            cwd: cwd.into(),
            prompt: prompt.into(),
            attachments: Vec::new(),
            always_allow: false,
            model: None,
            flow,
        }
    }

    #[test]
    fn held_tasks_come_back_from_their_file_as_they_were_in_their_order() {
        let dir = std::env::temp_dir().join(format!("dove-waiting-tasks-{}", std::process::id()));
        let path = dir.join("waiting-tasks.json");
        let first = Kept {
            attachments: vec!["/shots/gutter.png".into()],
            always_allow: true,
            model: Some("anthropic/claude-sonnet".into()),
            ..kept("/p/markov", "/data/task-trees/markov-1/task-markov", "Build a Markov text generator", Some(KeptFlow::Saved { id: "team".into() }))
        };
        let second = kept("/p/todo", "/p/todo", "Add a REST API", None);
        let third = kept("/p/plot", "/p/plot", "Plot in ASCII", Some(KeptFlow::File { path: "/p/plot/.dove/flows/review.dove-flow".into() }));
        let tasks = vec![first.clone(), second, third];
        write(&path, &tasks).unwrap();
        assert_eq!(read(&path), tasks, "every choice and the order come back");
        assert_eq!(KeptFlow::of(&first.flow.as_ref().unwrap().choice()), first.flow, "the flow comes back as chosen");
        assert_eq!(KeptFlow::of(&FlowChoice::TestRun { flow: "x".into(), post: false, file: None }), None, "a Test run isn't kept");
        write(&path, &[]).unwrap();
        assert!(!path.exists(), "none waits: no file");
        assert_eq!(read(&path), Vec::new());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_projects_saved_tasks_come_back_in_order_the_others_stay_saved() {
        let saved = vec![kept("/p/a", "/p/a", "one", None), kept("/p/b", "/p/b", "two", None), kept("/p/a", "/p/a", "three", None)];
        let (now, later) = split_wanted(saved, &["/p/a".into()]);
        assert_eq!(now.iter().map(|kept| kept.prompt.as_str()).collect::<Vec<_>>(), ["one", "three"]);
        assert_eq!(later.iter().map(|kept| kept.prompt.as_str()).collect::<Vec<_>>(), ["two"]);
    }

    #[test]
    fn a_held_task_is_kept_with_how_it_was_started_after_those_not_back_yet() {
        let cx = gpui_test::TestAppContext::single();
        cx.update(|cx| {
            crate::agents::tests::install_store(cx);
            let session = cx.new(|_| crate::agents::tests::session_in("/p/a"));
            let older = kept("/p/b", "/p/b", "from before the quit", None);
            let waiting = cx.default_global::<Waiting>();
            waiting.loaded = true;
            waiting.saved.push(older.clone());
            hold(&session, "fix the gutter".into(), vec![Attachment::from_path("/shots/gutter.png")], Some("/p/a".into()), false, cx);
            let held = Kept { attachments: vec!["/shots/gutter.png".into()], ..kept("/p/a", "/p/a", "fix the gutter", None) };
            assert_eq!(super::kept(cx), [older.clone(), held]);
            forget(session.entity_id(), cx);
            assert_eq!(super::kept(cx), [older], "stopped while it waits, it is not kept");
        });
    }

    #[test]
    fn a_task_back_from_a_quit_waits_for_you_unless_interrupted_tasks_resume() {
        assert!(parked_on_return(false), "Resume interrupted tasks off: it waits for Start");
        assert!(!parked_on_return(true), "on: it waits for a free slot and starts by itself");
        let cx = gpui_test::TestAppContext::single();
        cx.update(|cx| {
            crate::agents::tests::install_store(cx);
            let (kept_one, new_one) = (cx.new(|_| crate::agents::tests::session()), cx.new(|_| crate::agents::tests::session()));
            hold(&kept_one, "from before the quit".into(), Vec::new(), None, parked_on_return(false), cx);
            hold(&new_one, "sent since".into(), Vec::new(), None, parked_on_return(true), cx);
            let parked_flags = |cx: &App| cx.global::<Waiting>().list.iter().map(|queued| queued.parked).collect::<Vec<_>>();
            assert_eq!(next(parked_flags(cx)), Some(1), "the one waiting for you never takes a free slot");
            let shown = held(&kept_one, cx).expect("it is held");
            assert!(shown.parked);
            assert_eq!(label_of(&kept_one, cx), PARKED);
            assert_eq!(label_of(&new_one, cx), waiting_label());
            assert_eq!(waiting_count(cx, |_| true), 1, "it needs you: not counted as waiting for a slot");
            start_now(&kept_one, cx);
            assert!(!parked(&kept_one, cx));
            assert_eq!(next(parked_flags(cx)), Some(0), "started, it goes first, in its place");
        });
    }
}
