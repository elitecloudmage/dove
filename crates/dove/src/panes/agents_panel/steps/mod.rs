//! What the chat shows while an agent works (frame "Agent at work ·
//! thinking, steps and every kind of tool"): each stretch of work is one
//! work log ([`super::chat::Row::Log`]), and every tool call and thought in
//! it one [`Step`]: an icon, a verb ("Read", "Searching"), what it touched
//! (file chips, a query, a command), and on the right exactly one of six
//! [`End`]s (a spinner, how long it took, failed, needs you, never ran,
//! stopped) after its inline counts (+4 −1). A step can open to a body
//! (a thought's text, the files a read read, a search's hits, an edit's
//! diff).
//!
//! # Adding a kind of step
//!
//! A kind is a unit struct implementing [`Kind`], in a module of its own,
//! listed in [`KINDS`] (the first kind that [`Kind::claims`] a call draws
//! it; [`other::Other`] takes the rest). The core builds every step's
//! line in the current wording first ([`line`]: "Ran cargo check",
//! "Fetched https://…") and the [`End`] from the call's status and
//! output ([`end_of`]); a kind then changes what it wants:
//!
//! - [`Kind::step`]: the line: icon, verb, object, detail, counts, badge
//!   (a "passed" pill, an "MCP" tag), its end (a "exit 101" failure),
//!   whether it opens (and what its object reads then, [`Step::opened`])
//!   and whether its body shows without opening (a running command's
//!   line, an edit's diff as it is written).
//! - [`Kind::body`]: what an opened step shows, drawn at [`Body::indent`];
//!   its controls take their ids from [`At::id`] so they stay unique.
//! - [`Kind::group_key`] and [`Kind::group`]: a long log ([`LONG`] steps
//!   and more) folds its steps by kind, one line each ("Read 12 files",
//!   "Ran 6 commands · 1 failed"); the default line is "Used 3 times".
//! - [`Kind::tally`]: what a folded log says of the kind ("read 2 files",
//!   "1 search"); `None` leaves it to the step count. Changed files and
//!   the last command show as chips under the folded line instead.
//! - [`Kind::is_card`] and [`Kind::card`]: a call with a [`ToolCard`] its
//!   kind draws as a card of its own ("Searched the web", "Tests") is no
//!   step but its own row between the logs ([`stands_alone`]); the other
//!   card calls are steps of the log around them.
//! - [`Kind::merge`]: steps of one kind in a row fold into one line
//!   ("Stepped over 3 times").
//! - [`Kind::timed`]: its steps show how long they have run beside the
//!   spinner, or took beside what failed ([`Step::time`]).
//!
//! Thoughts aren't tool calls: [`thought`] builds and draws them. Guards
//! aren't either: [`guard`] places each firing's line after the call it
//! acted on. The kinds that keep the core's line for now (stubs for the
//! modules that draw them next): [`mcp`].
//! Calls that aren't steps at all ([`is_work`]: handing work out, an
//! agent's result, a call you said no to) are other rows' to show.

mod after_log;
mod agents;
mod asks;
mod card;
mod console;
mod debugger;
pub(super) mod edit;
mod guard;
mod language_server;
mod log;
pub(super) mod mcp;
mod other;
pub(super) mod read;
pub(super) mod search;
mod servers;
mod testing;
mod thought;
mod web;

use std::{
    ops::Range,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use dove_agents::{Item, ItemId, ToolCall, ToolCard, ToolKind, ToolStatus};
use gpui_kit::assets::IconName;
use gpui_kit::*;

use super::{chat::From, task_view::TaskView};
use crate::theme::Tokens;

/// From this many steps on, a log folds its steps by kind.
pub(super) const LONG: usize = 12;

/// What a log's steps are built from: its session's items and times.
pub(super) struct Facts<'a> {
    pub items: &'a [Item],
    pub times: &'a [SystemTime],
    /// The session is at work: a call that hasn't finished is running, not
    /// stopped.
    pub working: bool,
    /// The calls waiting for your answer.
    pub waiting: &'a [ItemId],
    /// When a thinking item streamed its last words (live; read back, the
    /// item after it says).
    pub ended: &'a dyn Fn(&ItemId) -> Option<SystemTime>,
    /// When a call that waited started running (live): its time counts
    /// from there, not from when it came.
    pub began: &'a dyn Fn(&ItemId) -> Option<SystemTime>,
}

/// How a step ended, or that it hasn't: what the right side shows.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum End {
    /// A spinner.
    Running,
    /// How long it took; `None`: unknown (read back), nothing shows.
    Took(Option<Duration>),
    /// "failed", or what failed ("exit 101", "1 failed").
    Failed(Option<SharedString>),
    /// Waiting for your answer.
    NeedsYou,
    /// A guard stopped it before it started.
    NeverRan,
    /// You pressed Stop.
    Stopped,
}

/// What a step touched, after its verb.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Object {
    Nothing,
    /// File chips with their file types' icons.
    Files(Vec<PathBuf>),
    /// A query or a command, in mono.
    Code(SharedString),
    /// Muted text: a thought's first line, "3 files".
    Note(SharedString),
    /// An agent: its role's mark and its name ("Reviewer"); `None`, a
    /// teammate's agent (a laptop): "Alice's agent".
    Agent { name: SharedString, role: Option<crate::kit::Role> },
    /// What never ran, struck through, in mono ("git push origin main").
    Struck(SharedString),
    /// A name as the app shows it, in full colour: a button's “Save
    /// changes”, a window's title.
    Name(SharedString),
    /// A place in a file, in blue mono ("gutter.rs:47").
    Place(SharedString),
}

/// A pill's colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tone {
    Good,
    Bad,
    Needs,
    Quiet,
}

/// A pill after the object ("passed"), or a square tag ("MCP").
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Badge {
    pub label: SharedString,
    pub tone: Tone,
    pub tag: bool,
}

impl Badge {
    pub fn pill(label: impl Into<SharedString>, tone: Tone) -> Self {
        Self { label: label.into(), tone, tag: false }
    }
}

/// One step of a log, as its line shows it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Step {
    /// Its item in the session's transcript.
    pub item: usize,
    /// The [`Kind::id`] of the kind that drew it.
    pub kind: &'static str,
    pub icon: IconName,
    /// "Read" once done, "Reading" while it runs.
    pub verb: SharedString,
    pub object: Object,
    /// Muted, after the object: "lines 38–52".
    pub detail: Option<SharedString>,
    /// Lines added and removed.
    pub counts: Option<(usize, usize)>,
    pub badge: Option<Badge>,
    pub end: End,
    /// It opens to a body.
    pub opens: bool,
    /// Its body shows without opening it.
    pub shows_body: bool,
    /// What the object reads while the step is open, when its body lists
    /// what the line said: "3 files" over the files read, nothing over a
    /// thought's text. `None`: the line stays as it is.
    pub opened: Option<Object>,
    /// A time beside its end, for a [`Kind::timed`] kind: how long it has
    /// run so far (beside the spinner), or took (beside what failed).
    pub time: Option<Duration>,
}

/// Where a step is drawn: its transcript and item, for unique ids.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct At {
    pub from: From,
    pub item: usize,
}

impl At {
    /// `chat-{what}-{transcript}-{item}`: unique per step in the chat (each
    /// agent's transcript counts its items from 0).
    pub fn id(&self, what: &str) -> SharedString {
        SharedString::from(format!("chat-{what}-{}-{}", from_id(self.from), self.item))
    }
}

/// What a body is drawn with.
pub(super) struct Body<'a> {
    pub at: At,
    /// The left padding that lines the body up with its step's verb.
    pub indent: f32,
    pub view: &'a TaskView,
    pub t: &'a Tokens,
}

/// A folded kind's line in a long log.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct GroupLine {
    pub icon: IconName,
    pub verb: SharedString,
    pub object: Object,
    pub counts: Option<(usize, usize)>,
    pub end: End,
}

/// A kind of step: see the module's docs.
pub(super) trait Kind: Sync {
    /// Its name: a step's [`Step::kind`], its default group's key.
    fn id(&self) -> &'static str;

    /// Whether it draws `call`.
    fn claims(&self, call: &ToolCall) -> bool;

    /// The step's line, from the core's (`step`).
    fn step(&self, call: &ToolCall, step: Step) -> Step {
        let _ = call;
        step
    }

    /// What the step shows opened (or, with [`Step::shows_body`], always).
    fn body(&self, call: &ToolCall, step: &Step, body: &Body, cx: &mut Context<TaskView>) -> Option<AnyElement> {
        let _ = (call, step, body, cx);
        None
    }

    /// Steps with the same key fold into one line in a long log.
    fn group_key(&self, call: &ToolCall) -> SharedString {
        let _ = call;
        SharedString::from(self.id())
    }

    /// The folded line of `steps` (two or more, with their calls).
    fn group(&self, calls: &[&ToolCall], steps: &[&Step]) -> GroupLine {
        let _ = calls;
        GroupLine {
            icon: steps[0].icon,
            verb: steps[0].verb.clone(),
            object: Object::Note(times(steps.len()).into()),
            counts: None,
            end: group_end(steps),
        }
    }

    /// What a folded log says of these calls: "read 2 files".
    fn tally(&self, calls: &[&ToolCall]) -> Option<String> {
        let _ = calls;
        None
    }

    /// What shows under a log at work after its steps, from the calls of
    /// this kind in it (the browser's Show browser); its ids from
    /// [`At::id`] (`at`: the log's first item).
    fn after_log(&self, calls: &[&ToolCall], at: At, t: &Tokens, cx: &mut Context<TaskView>) -> Option<AnyElement> {
        let _ = (calls, at, t, cx);
        None
    }

    /// Whether it has [`Self::after_log`] lines: only its calls are copied
    /// for them, on each frame of a log at work.
    fn has_after_log(&self) -> bool {
        false
    }

    /// Whether `call` (one with a [`ToolCard`]) shows as a card of its own
    /// between the logs rather than a step of one.
    fn is_card(&self, call: &ToolCall) -> bool {
        let _ = call;
        false
    }

    /// Its running steps show how long they have run beside the spinner,
    /// and its failed ones how long they took beside what failed
    /// ([`Step::time`]): a command's "12s ◌", "exit 101 14s".
    fn timed(&self) -> bool {
        false
    }

    /// The card of a call [`Kind::is_card`] stands alone, the chat's width
    /// ([`Body::indent`] 0); its controls take their ids from [`At::id`].
    fn card(&self, call: &ToolCall, body: &Body, cx: &mut Context<TaskView>) -> Option<AnyElement> {
        let _ = (call, body, cx);
        None
    }

    /// Fold step `next` into `last`, the step just before it and of this
    /// kind ("Stepped over 3 times"): `true` once `last` stands for both.
    fn merge(&self, last: &mut Step, next: &Step) -> bool {
        let _ = (last, next);
        false
    }
}

/// Every kind but the catch-all, in the order they are asked.
static KINDS: &[&dyn Kind] = &[
    // Before edits: a rename writes files, and is the language server's.
    &language_server::LanguageServer,
    &edit::Edit,
    &read::Read,
    &search::Search,
    &debugger::Debugger,
    &servers::Servers,
    &testing::Testing,
    &console::Console,
    &web::Web,
    &mcp::Mcp,
    &agents::Agents,
    &asks::Asks,
    &guard::Guard,
];

/// The kind that draws `call`.
fn kind_of(call: &ToolCall) -> &'static dyn Kind {
    KINDS.iter().copied().find(|kind| kind.claims(call)).unwrap_or(&other::Other)
}

/// Whether `call` is a card of its own between the logs ([`Kind::is_card`]),
/// not a step.
pub(super) fn stands_alone(call: &ToolCall) -> bool {
    call.card.is_some() && kind_of(call).is_card(call)
}

pub(super) use web::shows_image;
pub(super) use asks::pause_said_again;

/// The kind named `id`.
fn kind(id: &str) -> &'static dyn Kind {
    KINDS.iter().copied().find(|kind| kind.id() == id).unwrap_or(&other::Other)
}

/// Whether a call is a step: handing work out and setting the plan are
/// the plan card's, a call you said no to (or a Never rule stopped) is its
/// outcome row ("You said no to cargo bench"), not a step that failed, and
/// what an agent handed back is its result.
pub(super) fn is_work(call: &ToolCall) -> bool {
    !hands_out(call) && !hands_in(call) && call.kind != ToolKind::Think && crate::approvals::outcome(call).is_none()
}

/// Whether a call hands work to agents: a task, or a message to one.
pub(super) fn hands_out(call: &ToolCall) -> bool {
    call.kind == ToolKind::Task || (call.kind == ToolKind::Other && (call.title == "message" || call.title.starts_with("message:")))
}

/// Whether a call handed an agent's work back: a `yield` that took (one
/// refused, say for a result that doesn't fit its schema, is a failed step
/// it tries again).
pub(super) fn hands_in(call: &ToolCall) -> bool {
    call.kind == ToolKind::Other && call.title == "yield" && call.status == ToolStatus::Done
}

/// Whether a call changes files (or will, while it runs).
pub(super) fn changes_files(call: &ToolCall) -> bool {
    matches!(call.kind, ToolKind::Edit | ToolKind::Delete | ToolKind::Move) && call.status != ToolStatus::Failed
}

/// The steps of item `range`, in order.
pub(super) fn steps(range: Range<usize>, facts: &Facts) -> Vec<Step> {
    let mut steps = Vec::new();
    for ix in range {
        match facts.items.get(ix) {
            Some(Item::Thinking { text, .. }) if !text.trim().is_empty() => steps.push(thought::step(ix, text, facts)),
            Some(Item::Tool(call)) if is_work(call) => {
                let kind = kind_of(call);
                let step = kind.step(call, base(ix, call, kind, facts));
                let merged = steps.last_mut().is_some_and(|last| last.kind == step.kind && kind.merge(last, &step));
                if !merged {
                    steps.push(step);
                }
            }
            _ => {}
        }
    }
    steps
}

/// The step's line as the core words it, for its kind to change.
fn base(item: usize, call: &ToolCall, kind: &dyn Kind, facts: &Facts) -> Step {
    let end = end_of(call, facts);
    let (verb, object) = line(call, end == End::Running);
    let time = match end {
        End::Running if kind.timed() => (facts.began)(&call.id)
            .or_else(|| facts.times.get(item).copied())
            .and_then(|started| SystemTime::now().duration_since(started).ok()),
        End::Failed(_) if kind.timed() => call.duration,
        _ => None,
    };
    let kind = kind.id();
    Step { item, kind, icon: icon_of(call), verb, object, detail: None, counts: None, badge: None, end, opens: false, shows_body: false, opened: None, time }
}

/// How a call ended, from its status, its output and the questions open.
pub(super) fn end_of(call: &ToolCall, facts: &Facts) -> End {
    if facts.waiting.contains(&call.id) {
        return End::NeedsYou;
    }
    match call.status {
        ToolStatus::Pending if facts.working && behind_a_question(call, facts) => End::NeedsYou,
        ToolStatus::Pending | ToolStatus::Running if facts.working => End::Running,
        ToolStatus::Pending | ToolStatus::Running => End::Stopped,
        ToolStatus::Done => End::Took(call.duration),
        ToolStatus::Failed => {
            let output = call.output.trim_start();
            // A command you stopped mid-run ends "[Cancelled]" in its own words.
            if output.starts_with("Not run: the user stopped") || output.starts_with("Interrupted: the user stopped") || output.trim_end().ends_with("[Cancelled]") {
                End::Stopped
            } else if output.starts_with("Not run:") || output.starts_with("Stopped by a guard") || output.starts_with("Dropped by a guard") {
                End::NeverRan
            } else {
                End::Failed(None)
            }
        }
    }
}

/// Whether `call`, not started, waits behind a call asking you: a turn's
/// calls start in order, so it starts once you answer (until then it
/// doesn't run, and there is nothing of it to stop).
fn behind_a_question(call: &ToolCall, facts: &Facts) -> bool {
    !facts.waiting.is_empty()
        && facts
            .items
            .iter()
            .take_while(|item| !matches!(item, Item::Tool(this) if this.id == call.id))
            .any(|item| matches!(item, Item::Tool(earlier) if facts.waiting.contains(&earlier.id)))
}

/// The icon of a call by its tool's kind.
fn icon_of(call: &ToolCall) -> IconName {
    match call.kind {
        ToolKind::Read => IconName::FileText,
        ToolKind::Edit | ToolKind::Move => IconName::FileCode,
        ToolKind::Delete => IconName::FileX,
        ToolKind::Search => IconName::Search,
        ToolKind::Execute => IconName::SquareTerminal,
        ToolKind::Fetch => IconName::Globe,
        ToolKind::Think | ToolKind::Task | ToolKind::Other => IconName::Wrench,
    }
}

/// The icon's size, as the frames draw each.
pub(super) fn icon_size(icon: IconName) -> f32 {
    match icon {
        IconName::FileCode | IconName::Bug | IconName::Plug => 15.,
        // An agent's message or wait, a guard, a team.
        IconName::MessageCircle | IconName::Clock | IconName::ShieldQuestionMark | IconName::Users => 15.,
        // What a guard dropped.
        IconName::Undo2 => 11.,
        IconName::Search => 14.,
        IconName::SquareTerminal => 12.,
        _ => 13.,
    }
}

/// A call's verb and what it acts on before its arguments name it:
/// ("Writing", "a file") while it runs, ("Wrote", "a file") once done.
/// `None`: the call reads as its own title.
fn verb(call: &ToolCall, running: bool) -> Option<(&'static str, &'static str)> {
    let pick = |now: &'static str, done: &'static str| if running { now } else { done };
    Some(match call.kind {
        ToolKind::Read => (pick("Reading", "Read"), "a file"),
        ToolKind::Edit if writes(call) => (pick("Writing", "Wrote"), "a file"),
        ToolKind::Edit => (pick("Editing", "Edited"), "a file"),
        ToolKind::Delete => (pick("Deleting", "Deleted"), "a file"),
        ToolKind::Move => (pick("Moving", "Moved"), "a file"),
        ToolKind::Execute => (pick("Running", "Ran"), "a command"),
        ToolKind::Search => (pick("Searching", "Searched"), "the code"),
        ToolKind::Fetch if is_intent(&call.title) => return None,
        ToolKind::Fetch if tool_is(call, "web_search") => (pick("Searching", "Searched"), "the web"),
        ToolKind::Fetch => (pick("Fetching", "Fetched"), "a page"),
        ToolKind::Other if tool_is(call, "yield") => (pick("Handing in", "Handed in"), "its result"),
        _ => return None,
    })
}

/// Whether a call's title is tool `name`'s ("write", "write: a.rs").
pub(super) fn tool_is(call: &ToolCall, name: &str) -> bool {
    call.title == name || call.title.strip_prefix(name).is_some_and(|rest| rest.starts_with(": "))
}

/// Whether a call is a `write` (a whole file, or a further file of one).
pub(super) fn writes(call: &ToolCall) -> bool {
    call.kind == ToolKind::Edit && tool_is(call, "write")
}

/// Whether a call names nothing yet: its arguments are still streaming,
/// and its title is only its tool's name ("write").
pub(super) fn bare(call: &ToolCall) -> bool {
    call.diff.is_none() && call.locations.is_empty() && call.title.chars().all(|c| c.is_ascii_lowercase() || c == '_')
}

/// Whether a tool call's title is what the model said it does (its
/// `intent`), rather than dove's "read: path" or "$ command".
pub(super) fn is_intent(title: &str) -> bool {
    if title.starts_with("$ ") {
        return false;
    }
    match title.split_once(": ") {
        Some((head, _)) => !head.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
        None => !title.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
    }
}

/// The core's line for a call: its verb and what it acts on ("Read" and
/// its files, "Ran" and its command, "Fetched" and its page), or the
/// model's own words for it.
pub(super) fn line(call: &ToolCall, running: bool) -> (SharedString, Object) {
    let title = call.title.lines().next().unwrap_or_default().trim();
    if is_intent(title) {
        return (SharedString::from(title.to_string()), Object::Nothing);
    }
    match verb(call, running) {
        Some((verb, what)) if bare(call) => (verb.into(), Object::Note(what.into())),
        Some((verb, _)) => {
            let files = matches!(call.kind, ToolKind::Read | ToolKind::Edit | ToolKind::Delete | ToolKind::Move).then(|| paths_of(call));
            let object = match files {
                Some(files) if !files.is_empty() => Object::Files(files),
                _ if call.kind == ToolKind::Execute => Object::Code(subject(call).into()),
                _ => Object::Note(subject(call).into()),
            };
            (verb.into(), object)
        }
        None => {
            let tool = title.split_once(": ").map_or(title, |(tool, _)| tool).trim_start_matches("$ ");
            let rest = subject(call);
            let verb = if running { "Using" } else { "Used" };
            if rest == tool { (verb.into(), Object::Code(tool.to_string().into())) } else { (verb.into(), Object::Note(format!("{tool} · {rest}").into())) }
        }
    }
}

/// What a call names: its file's name, or its command.
pub(super) fn subject(call: &ToolCall) -> String {
    if let Some(path) = call.diff.as_ref().map(|diff| diff.path.as_path()).or_else(|| call.locations.first().map(PathBuf::as_path)) {
        return file_name(path);
    }
    let title = call.title.strip_prefix("$ ").unwrap_or(&call.title);
    let title = title.split_once(": ").map_or(title, |(_, rest)| rest);
    title.lines().next().unwrap_or_default().trim().to_string()
}

pub(super) fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.to_string_lossy().into_owned(), |name| name.to_string_lossy().into_owned())
}

/// The files a call reads or changes: its diff's (a call that wrote
/// several has an item per further file), else every file it names.
pub(super) fn paths_of(call: &ToolCall) -> Vec<PathBuf> {
    if let Some(diff) = &call.diff {
        return vec![diff.path.clone()];
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    for path in &call.locations {
        if !paths.contains(path) {
            paths.push(path.clone());
        }
    }
    paths
}

/// The lines a call added and removed: from its diff, else (a call read
/// back from a saved transcript) from what its card says it replaced;
/// `None` when neither says.
pub(super) fn call_counts(call: &ToolCall) -> Option<(usize, usize)> {
    if let Some(diff) = &call.diff {
        return Some(crate::changes::edits::line_counts(diff.old_text.as_deref(), &diff.new_text));
    }
    let Some(ToolCard::Edit(card)) = &call.card else { return None };
    Some(card.files.iter().flat_map(|file| &file.hunks).fold((0, 0), |(added, removed), hunk| {
        let (a, r) = crate::changes::edits::line_counts(Some(&hunk.removed.join("\n")), &hunk.added.join("\n"));
        (added + a, removed + r)
    }))
}

/// "once", "4 times".
fn times(n: usize) -> String {
    if n == 1 { "once".to_string() } else { format!("{n} times") }
}

/// The end of a folded kind: running while one of its steps runs, then
/// what waits on you, then its failures ("1 failed"), else the time they
/// took together.
pub(super) fn group_end(steps: &[&Step]) -> End {
    if steps.iter().any(|step| step.end == End::Running) {
        return End::Running;
    }
    if steps.iter().any(|step| step.end == End::NeedsYou) {
        return End::NeedsYou;
    }
    let failed = steps.iter().filter(|step| matches!(step.end, End::Failed(_))).count();
    if failed > 0 {
        return End::Failed(Some(format!("{failed} failed").into()));
    }
    let took: Vec<Duration> = steps.iter().filter_map(|step| if let End::Took(took) = step.end { took } else { None }).collect();
    End::Took((!took.is_empty()).then(|| took.iter().sum()))
}

/// One kind's steps in a long log, by their index in the log's steps.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Group {
    pub key: SharedString,
    pub steps: Vec<usize>,
}

/// The steps folded by kind, each kind where its first step is. A running
/// step stays out (it shows on its own after them).
pub(super) fn groups(steps: &[Step], items: &[Item]) -> Vec<Group> {
    let mut groups: Vec<Group> = Vec::new();
    for (ix, step) in steps.iter().enumerate() {
        if step.end == End::Running {
            continue;
        }
        let key = match items.get(step.item) {
            Some(Item::Tool(call)) => kind(step.kind).group_key(call),
            _ => SharedString::from(step.kind),
        };
        match groups.iter_mut().find(|group| group.key == key) {
            Some(group) => group.steps.push(ix),
            None => groups.push(Group { key, steps: vec![ix] }),
        }
    }
    groups
}

/// A folded kind's line.
pub(super) fn group_line(group: &Group, steps: &[Step], items: &[Item]) -> GroupLine {
    let members: Vec<&Step> = group.steps.iter().filter_map(|ix| steps.get(*ix)).collect();
    if members[0].kind == thought::ID {
        return thought::group(&members);
    }
    let calls: Vec<&ToolCall> = members.iter().filter_map(|step| call_at(items, step.item)).collect();
    kind(members[0].kind).group(&calls, &members)
}

fn call_at(items: &[Item], ix: usize) -> Option<&ToolCall> {
    match items.get(ix) {
        Some(Item::Tool(call)) => Some(call),
        _ => None,
    }
}

/// What a folded log says it did, kind by kind ("read 2 files", "1
/// search"); the step count when no kind says.
pub(super) fn tallies(steps: &[Step], items: &[Item]) -> Vec<String> {
    let mut kinds: Vec<&'static str> = Vec::new();
    for step in steps {
        if !kinds.contains(&step.kind) {
            kinds.push(step.kind);
        }
    }
    let said: Vec<String> = kinds
        .into_iter()
        .filter_map(|id| {
            let calls: Vec<&ToolCall> = steps.iter().filter(|step| step.kind == id).filter_map(|step| call_at(items, step.item)).collect();
            if calls.is_empty() { None } else { kind(id).tally(&calls) }
        })
        .collect();
    if said.is_empty() && steps.len() > 1 { vec![count(steps.len(), "step", "steps")] } else { said }
}

/// "1 step", "6 steps".
pub(super) fn count(n: usize, one: &str, many: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {many}") }
}

/// The files a log changed, each once, with the lines added and removed
/// (`None` when one of its changes doesn't say).
pub(super) fn changed_files(steps: &[Step], items: &[Item]) -> Vec<(PathBuf, Option<(usize, usize)>)> {
    let mut files: Vec<(PathBuf, Option<(usize, usize)>)> = Vec::new();
    // A guard's line names the call it acted on: the call counts once.
    for call in steps.iter().filter(|step| step.kind != guard::ID).filter_map(|step| call_at(items, step.item)).filter(|call| changes_files(call)) {
        let counts = call_counts(call);
        for path in paths_of(call) {
            match files.iter_mut().find(|(known, _)| *known == path) {
                Some((_, sum)) => *sum = sum.zip(counts).map(|((a, r), (more_a, more_r))| (a + more_a, r + more_r)),
                None => files.push((path, counts)),
            }
        }
    }
    files
}

/// Whether a step waits on you: its request, or a guard's pause.
pub(super) fn waits_on_you(step: &Step) -> bool {
    step.end == End::NeedsYou || step.badge.as_ref().is_some_and(|badge| badge.tone == Tone::Needs && !badge.tag)
}

/// Whether you stopped the turn of `steps`: a step ended stopped that
/// wasn't a call you stopped alone with its own Stop (its turn went on).
pub(super) fn turn_stopped(steps: &[Step], items: &[Item]) -> bool {
    steps.iter().any(|step| step.end == End::Stopped && !call_at(items, step.item).is_some_and(stopped_alone))
}

/// Whether the user stopped `call` alone: its result says the turn goes on.
fn stopped_alone(call: &ToolCall) -> bool {
    call.output.trim_start().lines().next().is_some_and(|first| first.starts_with("Interrupted: the user stopped") && first.contains("your turn goes on"))
}

/// The line over a log: "Working 24s" / "Worked 38s" ("Thought 4s" when
/// it only thought; "Waiting for you" while a step waits on you;
/// "Stopped after 21s" when you stopped its turn), and after it, opened, at work
/// or stopped, "5 steps · 1 file changed"; folded, what it did ("read 2
/// files · 1 search").
pub(super) fn header(steps: &[Step], items: &[Item], live: bool, open: bool, took: Duration) -> (String, String) {
    let only_thought = !steps.is_empty() && steps.iter().all(|step| step.kind == thought::ID);
    let waiting = steps.iter().any(waits_on_you);
    let stopped = !live && !waiting && turn_stopped(steps, items);
    let verb = match (live, only_thought) {
        (true, _) => "Working",
        (false, true) => "Thought",
        (false, false) => "Worked",
    };
    let title = if waiting {
        "Waiting for you".to_string()
    } else if stopped {
        format!("Stopped after {}", clock(took))
    } else {
        format!("{verb} {}", clock(took))
    };
    let rest: Vec<String> = if live || open || stopped || waiting {
        let changed = changed_files(steps, items).len();
        [(steps.len() > 1).then(|| count(steps.len(), "step", "steps")), (changed > 0).then(|| format!("{} changed", count(changed, "file", "files")))]
            .into_iter()
            .flatten()
            .collect()
    } else if only_thought {
        Vec::new()
    } else {
        tallies(steps, items)
    };
    (title, rest.into_iter().map(|part| format!(" · {part}")).collect())
}

/// When the work of `range` started and how long it took: from the
/// message that set it off (else its first item) to the item after it
/// (else its last item's end, or now while it is at work).
pub(super) fn span(items: &[Item], times: &[SystemTime], range: Range<usize>, live: bool, now: SystemTime) -> Duration {
    let at = |ix: usize| times.get(ix).copied();
    // Over the blank answers models send before a call, to your message.
    let before = (0..range.start).rev().find(|ix| !matches!(&items[*ix], Item::Assistant { text, .. } if text.trim().is_empty()));
    let start = match before.map(|ix| &items[ix]) {
        Some(Item::User { text, .. }) if !crate::panes::agent::turns::is_injected(text) => before.and_then(at),
        _ => None,
    }
    .or_else(|| at(range.start));
    let Some(start) = start else { return Duration::ZERO };
    let end = if live {
        Some(now)
    } else {
        // What follows in the same turn ends it; a message of yours (a
        // Resume after a stop, a follow-up) starts another turn, however
        // much later: the log ended with its own last step.
        let next = items.get(range.end).filter(|item| !matches!(item, Item::User { .. }));
        next.and_then(|_| at(range.end)).or_else(|| {
            let last = range.end.checked_sub(1)?;
            let took = call_at(items, last).and_then(|call| call.duration).unwrap_or_default();
            at(last).map(|time| time + took)
        })
    };
    end.and_then(|end| end.duration_since(start).ok()).unwrap_or_default()
}

/// A log's time: "6s", "6m 12s", "1h 4m".
pub(super) fn clock(took: Duration) -> String {
    let secs = took.as_secs();
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m {}s", secs / 60, secs % 60),
        _ => format!("{}h {}m", secs / 3600, secs % 3600 / 60),
    }
}

/// A step's time: "<0.1s" (what would read "0.0s"), "0.3s", "1.1s", "4s" (a
/// thought's, whole seconds), "12s", "1m 40s".
pub(super) fn took_label(took: Duration) -> String {
    let secs = took.as_secs_f64();
    if took < Duration::from_millis(50) {
        "<0.1s".to_string()
    } else if secs < 9.95 && took.subsec_nanos() != 0 {
        format!("{secs:.1}s")
    } else if secs < 59.5 {
        format!("{}s", secs.round() as u64)
    } else {
        let secs = secs.round() as u64;
        match secs % 60 {
            0 => format!("{}m", secs / 60),
            rest => format!("{}m {rest}s", secs / 60),
        }
    }
}

/// A transcript in an id: "s" for the one shown, an agent's index.
pub(super) fn from_id(from: From) -> String {
    match from {
        From::Shown => "s".to_string(),
        From::Agent(agent) => agent.to_string(),
    }
}
