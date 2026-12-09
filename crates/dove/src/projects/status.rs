//! Each project's live status, read from the stores every view shares: its
//! git branch and changes (its [`Project`], or `.git/HEAD` for a project
//! that isn't open), its agents (the sessions working in its folder), the
//! build runner's run when it builds this folder, and the tests when the
//! test explorer shows this folder.

use std::{
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use dove_agents::{AgentInfo, Approval, Item, PlanStatus, Status, TaskState};
use gpui_kit::*;

use super::model;
use crate::{
    agents::{AgentSession, AgentStore},
    chrome::{agent_stack::activity_line, workers},
    panes::{build, tests as test_panes},
    project::Project,
    settings,
};

/// Where an agent is, as the projects views colour it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentState {
    NeedsYou,
    Working,
    Done,
    Failed,
    Idle,
}

impl AgentState {
    pub fn of(session: &AgentSession) -> Self {
        if session.needs_you() {
            return AgentState::NeedsYou;
        }
        match session.status() {
            Status::Starting | Status::Working => AgentState::Working,
            Status::NeedsYou => AgentState::NeedsYou,
            Status::Done => AgentState::Done,
            Status::Failed(_) => AgentState::Failed,
            // Interrupted is no failure: its line says what happened.
            Status::Idle | Status::Exited | Status::Interrupted => AgentState::Idle,
        }
    }

    pub fn is_running(self) -> bool {
        matches!(self, AgentState::NeedsYou | AgentState::Working)
    }
}

/// One agent session of a project.
#[derive(Clone, PartialEq)]
pub struct AgentRow {
    pub session: Entity<AgentSession>,
    pub info: AgentInfo,
    /// The session's title, else the agent's name.
    pub name: SharedString,
    /// What it is doing: the open question, the running tool, its latest text.
    pub activity: SharedString,
    pub state: AgentState,
    /// How far along its plan or task board is, when it has one.
    pub progress: Option<f32>,
    pub cost: Option<f64>,
    /// The question it is blocked on.
    pub approval: Option<Approval>,
    /// Workers (Flock) at work.
    pub workers: usize,
    /// Files changed, lines added and removed.
    pub changes: (usize, usize, usize),
}

/// Something an agent did, for the All projects cards.
#[derive(Clone, PartialEq)]
pub struct Event {
    pub info: AgentInfo,
    pub text: SharedString,
    pub time: SystemTime,
}

/// A project as the pills, the sheet and All projects show it.
#[derive(Clone, PartialEq)]
pub struct ProjectStatus {
    pub root: PathBuf,
    pub name: SharedString,
    pub initials: SharedString,
    /// Index into the theme's avatar hues.
    pub hue: usize,
    /// Its pill index, when open in this window.
    pub open: Option<usize>,
    pub branch: Option<SharedString>,
    /// Changed files, when git status was read.
    pub dirty: Option<usize>,
    /// Its agents: needs-you first, then by last activity.
    pub agents: Vec<AgentRow>,
    pub needs_you: usize,
    pub running: usize,
    /// Its tasks waiting for a free slot (Settings › Agents › Tasks at once).
    pub waiting: usize,
    /// Agents that finished (or failed) while the project was in the
    /// background, not looked at yet.
    pub unseen: usize,
    /// What its agents have spent, and what of it sessions started today.
    pub cost: f64,
    pub cost_today: f64,
    /// The mean known progress of its running agents.
    pub progress: Option<f32>,
    /// The build runner's run, when it builds this folder.
    pub build: Option<build::RunStatus>,
    /// The tests, when the test explorer shows this folder.
    pub tests: Option<test_panes::Signals>,
    /// Its agents' latest activity, newest first.
    pub events: Vec<Event>,
    /// Whether it has a saved layout (blocks) yet.
    pub has_layout: bool,
    /// When its repository last changed (a commit, a checkout, staging), in
    /// Unix seconds.
    pub last_change: Option<i64>,
}

impl ProjectStatus {
    /// Agents at work or news to look at.
    pub fn busy(&self) -> bool {
        self.running > 0 || self.unseen > 0
    }
}

/// One project to report on: its folder, its `Project` when open, and how
/// many finished agents it has not shown yet.
pub struct Source<'a> {
    pub root: &'a Path,
    pub project: Option<&'a Entity<Project>>,
    pub open: Option<usize>,
    pub unseen: usize,
}

/// Events listed per project.
const EVENTS: usize = 6;

/// The status of each of `sources`, in order.
pub fn collect(sources: &[Source], cx: &App) -> Vec<ProjectStatus> {
    let roots: Vec<&Path> = sources.iter().map(|source| source.root).collect();
    let mut agents: Vec<Vec<AgentRow>> = vec![Vec::new(); sources.len()];
    let mut events: Vec<Vec<Event>> = vec![Vec::new(); sources.len()];
    let mut today: Vec<f64> = vec![0.; sources.len()];
    let midnight = local_midnight();
    for entity in AgentStore::read_global(cx).sessions() {
        let session = entity.read(cx);
        let Some(ix) = owner(&roots, session.cwd()).or_else(|| {
            // A task on a branch of its own works in one of the project's
            // task worktrees.
            roots.iter().position(|root| dove_os::paths::within(&crate::shell::branches::task_trees(root), session.cwd()))
        }) else {
            continue;
        };
        let row = agent_row(entity, session);
        if let Some(cost) = row.cost
            && started_at(session).is_some_and(|started| started >= midnight)
        {
            today[ix] += cost;
        }
        events[ix].extend(session.work().activity().iter().rev().take(EVENTS).map(|activity| Event {
            info: session.info().clone(),
            text: activity.title.clone(),
            time: activity.time,
        }));
        agents[ix].push(row);
    }
    let run = build::run_status(cx);
    let tests = test_panes::store::read_store(cx)
        .and_then(|store| store.root().map(Path::to_path_buf))
        .map(|root| (root, test_panes::signals(cx)));

    sources
        .iter()
        .enumerate()
        .map(|(ix, source)| {
            let name: SharedString = source
                .root
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| source.root.to_string_lossy().into_owned())
                .into();
            let (branch, dirty) = match source.project.and_then(|project| project.read(cx).git().cloned()) {
                Some(git) => (Some(SharedString::from(git.branch.name.clone())), Some(git.files.len())),
                None => (read_head(source.root).map(SharedString::from), None),
            };
            let rows = std::mem::take(&mut agents[ix]);
            // As the status bar counts it: a request with a card each, else
            // one for a task that waits on you without one (cut off when
            // dove closed, kept until you Start it); with what waits in the
            // project while it isn't open.
            let needs_you = rows
                .iter()
                .map(|row| crate::approvals::cards_or_one(row.session.read(cx), crate::tasks::summarize(&row.session, cx).column))
                .sum::<usize>()
                + super::unopened::count(source.root, cx);
            let running = rows.iter().filter(|row| row.state.is_running()).count();
            let known: Vec<f32> = rows
                .iter()
                .filter(|row| row.state.is_running())
                .filter_map(|row| row.progress)
                .collect();
            let progress = (!known.is_empty()).then(|| known.iter().sum::<f32>() / known.len() as f32);
            let mut project_events = std::mem::take(&mut events[ix]);
            project_events.sort_by_key(|event| std::cmp::Reverse(event.time));
            project_events.truncate(EVENTS);
            ProjectStatus {
                initials: model::initials(&name).into(),
                hue: model::hue(&name, 8),
                root: source.root.to_path_buf(),
                open: source.open,
                branch,
                dirty,
                needs_you,
                running,
                waiting: crate::tasks::waiting_of(Some(source.root), cx),
                unseen: source.unseen,
                cost: rows.iter().filter_map(|row| row.cost).sum(),
                cost_today: today[ix],
                progress,
                build: run.as_ref().filter(|run| dove_os::paths::same_path(&run.root, source.root)).cloned(),
                tests: tests
                    .as_ref()
                    .filter(|(root, _)| dove_os::paths::same_path(root, source.root))
                    .map(|(_, signals)| *signals),
                events: project_events,
                has_layout: settings::layout_path(source.root).is_file(),
                last_change: last_change(source.root),
                agents: rows,
                name,
            }
        })
        .collect()
}

/// Which of `roots` a session working in `cwd` belongs to: the deepest
/// root holding it.
fn owner(roots: &[&Path], cwd: &Path) -> Option<usize> {
    roots
        .iter()
        .enumerate()
        .filter(|(_, root)| dove_os::paths::within(root, cwd))
        .max_by_key(|(_, root)| root.as_os_str().len())
        .map(|(ix, _)| ix)
}

fn agent_row(entity: &Entity<AgentSession>, session: &AgentSession) -> AgentRow {
    let state = AgentState::of(session);
    let list = workers::workers(session.subagents(), session.messages(), false);
    let work = session.work();
    let (added, removed) = work.totals();
    AgentRow {
        session: entity.clone(),
        info: session.info().clone(),
        name: if session.has_title() {
            session.title()
        } else {
            SharedString::from(session.info().name.clone())
        },
        activity: activity_line(session),
        state,
        progress: match state {
            AgentState::Done => Some(1.),
            _ => plan_progress(session.items()).or_else(|| board_progress(session)),
        },
        cost: session.usage().cost_usd,
        approval: session.approval().cloned(),
        workers: list.running,
        changes: (work.files().len(), added, removed),
    }
}

/// The share of the latest plan that is done.
fn plan_progress(items: &[Item]) -> Option<f32> {
    items.iter().rev().find_map(|item| match item {
        Item::Plan { entries, .. } if !entries.is_empty() => {
            let done = entries.iter().filter(|entry| entry.status == PlanStatus::Done).count();
            Some(done as f32 / entries.len() as f32)
        }
        _ => None,
    })
}

/// The share of a Flock run's board that is done.
fn board_progress(session: &AgentSession) -> Option<f32> {
    let tasks: Vec<_> = session
        .board()
        .iter()
        .filter(|task| task.status != TaskState::Dropped)
        .collect();
    if tasks.is_empty() {
        return None;
    }
    let done = tasks.iter().filter(|task| task.status == TaskState::Done).count();
    Some(done as f32 / tasks.len() as f32)
}

/// When the session started, on the wall clock.
fn started_at(session: &AgentSession) -> Option<SystemTime> {
    SystemTime::now().checked_sub(session.started_at().elapsed())
}

/// Today's local midnight.
fn local_midnight() -> SystemTime {
    use chrono::{Local, TimeZone as _};
    let now = Local::now();
    now.date_naive()
        .and_hms_opt(0, 0, 0)
        .and_then(|midnight| Local.from_local_datetime(&midnight).earliest())
        .map(SystemTime::from)
        .unwrap_or_else(SystemTime::now)
}

/// Now, in Unix seconds.
pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

/// Seconds since `time`.
pub fn secs_since(time: SystemTime) -> u64 {
    SystemTime::now().duration_since(time).map_or(0, |since| since.as_secs())
}

/// The `.git` directory of `root` (following a worktree's `gitdir:` file).
pub(crate) fn git_dir(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git);
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let dir = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
    Some(if dir.is_absolute() { dir } else { root.join(dir) })
}

/// The checked-out branch of the repository at `root` (or the short commit
/// id when detached), read from `.git/HEAD` without running git.
fn read_head(root: &Path) -> Option<String> {
    let head = std::fs::read_to_string(git_dir(root)?.join("HEAD")).ok()?;
    let head = head.trim();
    match head.strip_prefix("ref:") {
        Some(reference) => {
            let reference = reference.trim();
            Some(reference.strip_prefix("refs/heads/").unwrap_or(reference).to_string())
        }
        None => Some(head.chars().take(7).collect()),
    }
}

/// When the repository at `root` last changed: the newest of its index
/// (staging, checkouts) and HEAD's reflog (commits), in Unix seconds.
fn last_change(root: &Path) -> Option<i64> {
    let dir = git_dir(root)?;
    [dir.join("index"), dir.join("logs").join("HEAD"), dir.join("HEAD")]
        .iter()
        .filter_map(|path| std::fs::metadata(path).ok()?.modified().ok())
        .max()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|since| since.as_secs() as i64)
}

#[cfg(test)]
mod tests {
    use core::prelude::v1::test;

    use super::*;
    use crate::agents::tests::{apply, session};

    #[test]
    fn an_interrupted_session_is_idle_on_its_project_never_failed_nor_running() {
        let mut interrupted = session();
        apply(&mut interrupted, vec![dove_agents::Event::Status(Status::Interrupted)]);
        let state = AgentState::of(&interrupted);
        assert_eq!(state, AgentState::Idle);
        assert!(!state.is_running());
    }
}
