//! The turn engine (§2): stream, run the tool batch (shared calls together,
//! exclusive ones alone), steer at the step boundary, follow-ups when idle,
//! abort with placeholder results, retries (§2.7), compaction triggers. One
//! inbox per session; emits `dove_agent_model::Event`s. Slice 5.
//!
//! An [`Agent`] owns one conversation. The main agent's transcript lives in
//! the [`SessionStore`]; a subagent's lives in memory. Everything that
//! happens asynchronously (UI commands, stream events, tool results, `ask`
//! questions, titles, MCP changes) arrives as an [`Inbox`] message, so the
//! agent thread is the only one touching its state.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    ops::ControlFlow,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use dove_agent_model::{
    Attachment, Command, CompactionEvent, ContextBreakdown, Deferred, Diff, EffortInfo, Event, FlowChoice, FlowEvent, ImageSource,
    Item, ItemId, ModelInfo, NodeState, NoticeLevel, PlanEntry, PlanStatus, RunOutcome, StartOptions, Status, ToolCall, ToolCard, ToolKind,
    ToolStatus, TriggerPayload, Usage as UiUsage, gateway_call, is_internal_url, str_arg, tool_kind, tool_title,
};
use dove_llm::{
    AbortSignal, AssistantMessage, CacheRetention, Content, Context, Effort, ErrorClass, Json, Message,
    Model, Providers, ResolvedAuth, StopReason, StreamEvent, StreamOptions, ToolResultMessage, ToolSpec, Usage,
    UserMessage,
    catalog::roles::ROLES,
    classify_error,
    http::{MAX_DELAY_MS, retry_after_hint},
    price,
};

pub(crate) mod auto_effort;
mod arguments;
mod batching;
mod drift;
mod guarding;
pub(crate) mod pausing;
mod learning;
mod live_edit;
mod paths;
pub(crate) mod resuming;
mod settled;
mod stalling;
mod waiting;

use crate::flow::{EntryOutcome, EntryWait, Payload, RunCx};
use crate::guards::{engine::Guards, matcher::StreamScan};
use guarding::{Guarded, RanCall};
use live_edit::LiveEdit;
use paths::PathScan;
use crate::{
    approval::{ALLOW_ONCE, ApprovalMode, ApprovalPolicy, Decision, REJECT_ONCE, approval_request},
    flow::{FlowRun, McpAllow, NodePath, RunMode, budget::{TaskBudget, usd}},
    mcp::{McpChange, McpStatus, deferred::McpSnapshot},
    prompt::{PromptInputs, agent_prompt, build_system_prompt},
    roles::Routing,
    runtime::{Shared, Thinking, home_dir},
    session::{
        Entry, EntryBody, SessionContext, SessionId, SessionInfo, SessionStore,
        compaction::{
            COMPACTION_IN_PLACE_PROMPT, CompactionPlan, CompactionSettings, NOTES_TOKENS, abandoned_edits,
            assemble_summary, carry_cost, compaction_trigger, condensed_tokens, estimate_tokens, in_place_notes,
            needs_compaction, pays_to_compact, plan_compaction, summary_max_tokens, summary_requests,
        },
        context::{TURN_END, TURN_START, build_context, interrupted_turn},
        owner,
        title::{TITLE_PROMPT, parse_title, title_messages},
    },
    subagent::{
        SubagentSpawner, TaskSpec,
        bus::{Hub, Member, Presence, SavedAgent, parse_message_ref},
        isolation::PathMap,
        policy,
        registry::{Desk, Registry, Spawner, default_name, role_text, yield_reminder},
    },
    tools::{
        AskAnswer, AskQuestion, Concurrency, EditStore, Hosted, PlanItem, PlanState, Scratch, ShownImage, Tier, Tool, ToolTier,
        ToolCx, ToolOutput, ToolUi, Turn, Yielded, image::load_image, message::flock_tools,
        task::{TaskStream, early_item, format_duration},
        plan::{self, PlanTool},
        gateway::{self, Gateway},
        edit, yield_,
        web::{self, WebTool},
    },
    warm_gate::head_key,
};

/// How often a subagent checks its parent's abort signal while waiting.
const ABORT_POLL: Duration = Duration::from_millis(100);
/// How long aborted tools get to report before placeholders replace them.
const ABORT_GRACE: Duration = Duration::from_secs(1);
/// How long MCP teardown may take when the session ends.
const MCP_SHUTDOWN: Duration = Duration::from_secs(3);
/// Tool output kept per call in the UI (the tail), in bytes.
const OUTPUT_LIMIT: usize = 256 * 1024;
/// Item id of the session's plan (the `plan` tool's).
const PLAN_ID: &str = "plan";
/// How often a compaction's notes report how far they are.
const NOTES_PROGRESS_EVERY: Duration = Duration::from_millis(250);
/// The error saved on a reply the user stopped (and on a compaction they
/// stopped).
pub(crate) const ABORTED: &str = "The user stopped this step.";

/// Where the agent's events go: the UI channel, or a subagent's registry.
pub(crate) type Emit = Arc<dyn Fn(Event) + Send + Sync>;

/// Everything the agent thread reacts to.
pub(crate) enum Inbox {
    Ui(Command),
    /// From the stream thread of request `n`.
    Stream(u64, StreamEvent),
    ToolProgress { batch: u64, index: usize, text: String },
    /// What a running call found so far, for its card.
    ToolCard { batch: u64, index: usize, card: ToolCard },
    ToolDone { batch: u64, index: usize, output: ToolOutput },
    /// `ask` blocks its tool thread on `reply`.
    Ask { questions: Vec<AskQuestion>, reply: mpsc::Sender<Option<Vec<AskAnswer>>> },
    /// A generated session title.
    Title(String),
    Mcp(McpChange),
    /// Mail arrived on the Flock bus.
    Flock,
    /// The reply to a refresh of the cached prompt, cut off as it began.
    Refreshed(Box<AssistantMessage>),
    /// A guard drafted from the user's correction (or not), and what the
    /// light model's replies cost.
    Learned { suggestion: Option<Box<dove_agent_model::GuardSuggestion>>, replies: Vec<AssistantMessage> },
    /// The prompt kept for a quiet conversation has had its refreshes
    /// (made up by [`Agent::next`], never sent).
    Lapsing,
    /// The session's Flock flow run moved on (its entry agent's token
    /// arrived, or it finished).
    Flow,
}

/// A message from the user: its text and the files attached to it.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct UserInput {
    pub text: String,
    pub attachments: Vec<Attachment>,
}

impl UserInput {
    pub(crate) fn text(text: String) -> Self {
        Self { text, attachments: Vec::new() }
    }
}

/// How a turn ended.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TurnEnd {
    Done,
    Aborted,
    Failed(String),
}

/// What a turn opens with.
enum Opening {
    /// A message: the user's, an assignment, mail that wakes the agent.
    Input(UserInput),
    /// Nothing new: the turn dove's closing cut off goes on
    /// (`Command::Resume`).
    Resumed,
}

/// A subagent's result.
pub(crate) struct ChildOutcome {
    pub exit_code: i32,
    pub output: String,
    pub structured: Option<Json>,
    pub usage: Usage,
    /// The user stopped its turn ([`Command::StopWorker`]): `output` says so.
    pub stopped_by_user: bool,
    /// Its transcript, to go on from (a flow continuation's retry).
    pub history: Vec<Entry>,
}

/// What a subagent needs besides [`Shared`].
pub(crate) struct ChildSetup {
    pub cwd: PathBuf,
    pub model: Model,
    pub effort: Option<Effort>,
    /// Its own Auto, when its lead runs Auto and nothing pins its effort.
    pub auto: Option<auto_effort::AutoEffort>,
    pub tools: Vec<Arc<dyn Tool>>,
    /// The subagent block (role, context, yield protocol), appended to the
    /// system prompt.
    pub role: String,
    pub policy: ApprovalPolicy,
    pub depth: usize,
    pub abort: AbortSignal,
    /// Its parent's signal to everything it started in the background: set
    /// at once when the parent stops or its session ends, where `abort` of
    /// an agent started while its call streamed hears of it a poll later.
    pub parent_abort: AbortSignal,
    pub emit: Emit,
    pub registry: Arc<Registry>,
    pub snapshots: Arc<EditStore>,
    pub artifacts_dir: PathBuf,
    /// Its seat on the Flock bus, joined by the spawner.
    pub flock: Option<Arc<Member>>,
    /// Its MCP surface: its flow node's grant on the session's frozen set.
    pub mcp: McpAllow,
    /// The session's approval desk; `None` runs truly headless.
    pub desk: Option<Arc<Desk>>,
    /// Its name in the flock (approval titles say who asks).
    pub name: Arc<str>,
    /// A revived agent's saved transcript, continued.
    pub history: Vec<Entry>,
    /// Extra environment for its commands (an isolated agent's
    /// `CARGO_TARGET_DIR`).
    pub env: Vec<(String, String)>,
    /// The session's scratch folder, shared with the whole session.
    pub scratch: Arc<Scratch>,
    /// An isolated agent's copy of the project.
    pub paths: Option<Arc<PathMap>>,
    /// The session it belongs to (where isolated copies go).
    pub session: String,
    /// The flow node it is a copy of.
    pub node: Option<NodePath>,
    /// The flow run it belongs to: charged with its spend, it waits while
    /// the run's budget is paused.
    pub flow_run: Option<Arc<FlowRun>>,
    /// Its node's budget per task (USD).
    pub budget_per_task: Option<f64>,
    /// A Team lead: the lead's orchestration guidance and `flockThinking`.
    pub leads: bool,
    /// Its parent's static system block, sent instead of its own so its
    /// first request reads the cache its lead wrote.
    pub static_block: Option<String>,
}

/// The transcript: the session store (main agent) or memory (subagents).
enum Log {
    Store { store: Arc<SessionStore>, cwd: PathBuf, session: Option<SessionId> },
    Memory { entries: Vec<Entry> },
}

impl Log {
    fn context(&self) -> anyhow::Result<SessionContext> {
        match self {
            Log::Store { session: None, .. } => Ok(SessionContext::default()),
            Log::Store { store, session: Some(id), .. } => store.context(id),
            Log::Memory { entries } => Ok(build_context(entries)),
        }
    }

    fn branch(&self) -> anyhow::Result<Vec<Entry>> {
        match self {
            Log::Store { session: None, .. } => Ok(Vec::new()),
            Log::Store { store, session: Some(id), .. } => store.branch(id),
            Log::Memory { entries } => Ok(entries.clone()),
        }
    }

    fn session(&self) -> Option<&SessionId> {
        match self {
            Log::Store { session, .. } => session.as_ref(),
            Log::Memory { .. } => None,
        }
    }
}

/// What a tool thread can reach.
struct RunCtx {
    cwd: PathBuf,
    snapshots: Arc<EditStore>,
    artifacts_dir: PathBuf,
    agent_dir: PathBuf,
    ui: Arc<dyn ToolUi + Send + Sync>,
    env: Vec<(String, String)>,
    /// The session's scratch folder (`TMPDIR`, `/tmp`).
    scratch: Arc<Scratch>,
    /// Arguments naming the lead's tree are pointed at this copy.
    paths: Option<Arc<PathMap>>,
    /// This agent's check runs, numbered by its steps.
    checks: crate::tools::bash::CheckRuns,
}

/// `ask` for the main agent: questions go through the inbox as approvals.
struct InboxUi(mpsc::Sender<Inbox>);

impl ToolUi for InboxUi {
    fn ask(&self, questions: Vec<AskQuestion>) -> Option<Vec<AskAnswer>> {
        let (reply, answer) = mpsc::channel();
        self.0.send(Inbox::Ask { questions, reply }).ok()?;
        answer.recv().ok().flatten()
    }
}

/// Subagents run headless: nobody can answer.
struct HeadlessUi;

impl ToolUi for HeadlessUi {
    fn ask(&self, _questions: Vec<AskQuestion>) -> Option<Vec<AskAnswer>> {
        None
    }
}

/// One streamed content block.
enum Block {
    Text { item: ItemId, text: String },
    Thinking { item: ItemId, text: String },
    /// `paths`: an edit's, following the files it names as they stream;
    /// `live`: an `edit`'s, reading its change as it streams.
    Tool { item: ItemId, id: String, name: String, json: String, paths: Option<PathScan>, live: Option<LiveEdit> },
}

enum Streamed {
    Done(AssistantMessage),
    Aborted(AssistantMessage),
    /// A guard cut it before its calls could run: what streamed so far,
    /// and the items it showed.
    Guarded(AssistantMessage, Vec<ItemId>),
}

enum Step {
    Message(AssistantMessage),
    Aborted,
    Failed(String),
}

/// How a compaction went; failures were reported as `Event::Compaction`.
enum Compacted {
    Done,
    Nothing,
    Aborted,
    Failed,
}

/// Why a compaction got no notes.
enum NoNotes {
    Aborted,
    Failed(String),
}

/// A request whose cached prompt is kept alive: while its turn waits, and
/// after a turn that finished, for the next one.
struct KeptWarm {
    model: Model,
    context: Arc<Context>,
    options: StreamOptions,
    auth: ResolvedAuth,
    /// When the provider last read the prompt (the request, or a refresh).
    touched: Instant,
    refreshes: u32,
    /// Its turn is over and nothing runs: kept for the user's next message,
    /// through [`IDLE_REFRESHES`] refreshes.
    idle: bool,
}

impl KeptWarm {
    /// The same prompt, kept for the user's next message from now on.
    fn into_idle(self) -> Self {
        Self { refreshes: 0, idle: true, ..self }
    }

    /// When the provider must have read the prompt again to keep it, read
    /// once every `after`.
    fn due(&self, after: Duration) -> Instant {
        // A prompt cached for an hour needs it twelve times less often.
        self.touched + if self.options.cache == CacheRetention::Long { after * 12 } else { after }
    }
}

/// How often one wait refreshes its cached prompt: three hours' worth. A
/// refresh costs a cache read of the conversation; letting the cache lapse
/// costs writing it again, about fifty times as much.
const KEEP_WARM_REFRESHES: u32 = 40;
/// How often the cached prompt of a conversation whose turn is over is
/// refreshed for the user's next message: an hour's worth. Of the pauses
/// that outlast the cache, four in five end within that hour; after it the
/// prompt is let go, or the conversation condensed first
/// ([`Agent::lapse`]). A subagent keeps none: its thread ends with its turn.
const IDLE_REFRESHES: u32 = 13;
/// The name of the thread a refresh goes out on.
pub(crate) const REFRESH_THREAD: &str = "dove-agent-refresh";

/// How many steps a first look may read on before it hands work out.
const LOOK_STEPS: u32 = 6;
/// The longest conversation (estimated tokens) a first look is taken in
/// by a lead that thinks at its session's effort. A request at another
/// effort makes the provider write the conversation after its first
/// message into its cache again.
const LOOK_MAX_CONVERSATION: u64 = 20_000;
/// The longest conversation (estimated tokens) in which a lead that handed
/// work out at its session's effort changes to `flockThinking` for the
/// rest of the job: writing the conversation into the cache again costs
/// less than the job's review at a high effort up to about here.
const FLOCK_MAX_CONVERSATION: u64 = 120_000;
/// The most a reply of the first look may write: room for a `task` call
/// with many assignments, not for an answer.
const LOOK_MAX_TOKENS: u32 = 16_000;

/// A tool call of the running batch.
struct Call {
    /// The name the model called (`tool` for a gateway call), which its
    /// result answers to; `name` and `args` are what runs.
    called: String,
    id: String,
    name: String,
    args: Json,
    item: ToolCall,
    started: Option<Instant>,
    exclusive: bool,
    output: Option<ToolOutput>,
    /// Put before its result: what of its arguments couldn't run.
    note: Option<String>,
}

struct Batch {
    id: u64,
    calls: Vec<Call>,
    /// The next call to schedule.
    next: usize,
    running: usize,
    /// An exclusive call is running.
    exclusive: bool,
    /// The running calls that change files: their index and paths.
    writing: Vec<(usize, Vec<String>)>,
    spawner: Option<Arc<Spawner>>,
    /// Each tool's latest started call, which its next call can wait for.
    turns: HashMap<String, Arc<Turn>>,
    /// Why its calls run, in the agent's words ([`Agent::words_of`]):
    /// what their permission cards quote.
    why: Option<String>,
}

impl Batch {
    /// Whether a call of `mode` must wait for the running ones. Changes to
    /// different files run together; nothing else runs alongside them, so a
    /// later call sees them done.
    fn waits(&self, mode: &Concurrency) -> bool {
        self.running > 0
            && match mode {
                Concurrency::Shared => self.exclusive || !self.writing.is_empty(),
                Concurrency::Exclusive => true,
                Concurrency::Files(paths) => {
                    self.exclusive
                        || self.running > self.writing.len()
                        || self.writing.iter().any(|(_, running)| Concurrency::overlaps(running, paths))
                },
            }
    }
}

struct PendingApproval {
    id: Arc<str>,
    /// The call it is about (always the batch's `next`).
    index: usize,
    /// Its dialog offered to allow the tool for the rest of the session.
    grant: bool,
}

struct PendingAsk {
    reply: mpsc::Sender<Option<Vec<AskAnswer>>>,
    questions: Vec<AskQuestion>,
    ids: Vec<Arc<str>>,
    /// Each question's answer: `None` until answered, and when dismissed.
    answers: Vec<Option<AskAnswer>>,
    /// Which questions are answered or dismissed.
    resolved: Vec<bool>,
}

impl PendingAsk {
    /// Hand the tool the answers given; `None` when every question was
    /// dismissed.
    fn send(self) {
        let given: Vec<AskAnswer> = self.answers.into_iter().flatten().collect();
        let _ = self.reply.send((!given.is_empty()).then_some(given));
    }
}

/// A subagent's `yield` state.
#[derive(Default)]
struct ChildState {
    /// The terminal yield (`Data`, `LastTurn` or `Error`).
    yielded: Option<Yielded>,
    /// Pieces handed in early (`part` labels), in order.
    sections: Vec<(String, Json)>,
    reminders: u32,
    /// Why the user stopped its turn ([`Command::StopWorker`]): its result.
    stopped: Option<String>,
}

pub(crate) struct Agent {
    shared: Arc<Shared>,
    cwd: PathBuf,
    depth: usize,
    model: Option<Model>,
    effort: Option<Effort>,
    /// Builtin (or the subagent's) tools; MCP tools are added to `tools`.
    local_tools: Vec<Arc<dyn Tool>>,
    /// What its requests list: its core tools, the on-demand gateway
    /// (`tools`, `tool`) and MCP's.
    tools: Vec<Arc<dyn Tool>>,
    /// The tools reached by name through `tool` ([`gateway::split`]).
    gateway: Option<Arc<Gateway>>,
    system: Vec<String>,
    /// The subagent role block, appended to the system prompt.
    role: Option<String>,
    /// A subagent's lead's static block, in place of its own (`ChildSetup`).
    static_block: Option<String>,
    tools_dirty: bool,
    /// The `config.json` generation this agent applied.
    config_generation: u64,
    /// The generation whose unreadable `config.json` was reported.
    config_warned: Option<u64>,
    /// The session set its thinking level (`SetThinking`); `thinking` in
    /// `config.json` no longer applies.
    thinking_explicit: bool,
    /// The session's MCP tools it gets: its flow node's grant.
    mcp: McpAllow,
    /// The Flock flow node it is (the entry agent's, a copy's); `None`: the
    /// conductor.
    node: Option<NodePath>,
    /// Its budget per task (a copy of a node that has one), as the user
    /// last raised it.
    task_budget: Option<f64>,
    /// A Team lead (or the session's own agent): it leads a flock.
    leads: bool,
    /// Its user (or, for a subagent, its assignment) asked for a review:
    /// the review agents it starts aren't declined (`subagent::policy`).
    review_asked: bool,
    /// What of its spend has been charged to its runs (USD).
    charged: f64,
    /// What of its tokens (in, out) has been counted to its run's step.
    tokens_counted: (u64, u64),
    /// The run budget warnings it has been reminded of.
    budget_warnings: u64,
    /// Notes about MCP servers that connected after the freeze, for the
    /// next step; the last note per server (not repeated).
    mcp_notes: Vec<String>,
    mcp_noted: HashMap<String, String>,
    /// Skill warnings already shown as notices (the prompt is rebuilt on a
    /// model change; a warning shows once).
    skills_warned: HashSet<String>,
    log: Log,
    inbox: mpsc::Receiver<Inbox>,
    tx: mpsc::Sender<Inbox>,
    emit: Emit,
    policy: ApprovalPolicy,
    headless: bool,
    /// The parent's abort (subagents).
    external_abort: Option<AbortSignal>,
    /// [`ChildSetup::parent_abort`] (subagents).
    parent_abort: Option<AbortSignal>,
    /// The running turn's abort.
    abort: AbortSignal,
    steering: VecDeque<UserInput>,
    follow_ups: VecDeque<UserInput>,
    /// A rewind that came while the turn was stopping (a tool still
    /// ending): made once the turn is over.
    held_rewind: Option<(usize, bool)>,
    /// `Command::Compact` came in while a turn ran: compact before the
    /// next request.
    compact_requested: bool,
    /// `Command::Resume` came in while a provider error is waited out:
    /// retry now rather than at the end of the wait.
    retry_now: bool,
    /// MCP servers said to have stopped answering, until they connect again.
    mcp_down: HashSet<String>,
    /// Images the running batch showed, saved after its results.
    shown: Vec<ShownImage>,
    /// Cards the running batch's calls ended with, by call id, saved after
    /// its results.
    cards: Vec<(String, ToolCard)>,
    answers: VecDeque<(Arc<str>, Arc<str>)>,
    approval: Option<PendingApproval>,
    /// The session's approval mode changed: the call waiting on the user
    /// is judged again ([`Self::recheck_pending`]).
    mode_changed: bool,
    ask: Option<PendingAsk>,
    /// Session totals.
    usage: Usage,
    /// Requests (stream ids), batches, items, approvals.
    requests: u64,
    batches: u64,
    /// Whether the checks passed with nothing changed since (a reminder to
    /// reply when the agent re-verifies settled work).
    settled: settled::Settled,
    /// Steps since the last change to the project (a reminder to reply, or
    /// make the change, when they drift into scratch work after green checks).
    drift: drift::Drift,
    /// The same failure again and again while it changes the same file.
    stuck: stalling::Stuck,
    approvals_requested: u64,
    items: u64,
    /// A revived worker's: how many entries its earlier runs left. Its item
    /// ids carry it, so they differ from those runs' (the IDE keeps one
    /// transcript and one change per worker, by item id).
    revival: usize,
    /// Tool call ids dispatched in this conversation (kept unique).
    call_ids: HashSet<String>,
    /// Tool items of the message being streamed, by call id.
    tool_items: HashMap<String, ToolCall>,
    /// When the newest compaction was written (Unix ms): usage reported
    /// before it no longer measures the context.
    last_compaction: Option<i64>,
    /// What the requests since the last compaction paid to carry the
    /// conversation beyond what a compaction would leave, in USD
    /// (`pays_to_compact`).
    carried: f64,
    /// The prompt tokens of the conversation's last request, with the model
    /// and effort it went to: what a provider's cache can serve of the next
    /// one. `None` once the conversation was cut or condensed.
    cached: Option<(Arc<str>, Option<Effort>, u64)>,
    /// The first look at a new job, while it lasts: the steps it may still
    /// take and the effort it thinks with ([`Self::first_look`]).
    look: Option<(u32, Effort)>,
    /// `flockThinking` while this lead runs a flock: the effort it thinks
    /// with from the hand-out until it works alone again
    /// ([`Self::first_look`]).
    flock_effort: Option<Effort>,
    /// The effort the last request was sent with.
    sent_with: Option<Effort>,
    status: Option<Status>,
    plan_shown: bool,
    /// The plan as the last change left it: the stop reminder reads it,
    /// and a rebuilt `plan` tool goes on with it.
    plan: Vec<PlanItem>,
    /// The session has no title yet and none was requested.
    title_wanted: bool,
    closed: bool,
    /// The user stopped the running turn (`Command::Cancel`). A turn that
    /// ends because the session closes without it was cut off by dove
    /// going away: it stays open in the transcript, for `Command::Resume`.
    stop_asked: bool,
    /// What the reopened session found cut off, until `Command::Resume`
    /// takes it up or the user goes on without it.
    interrupted: Option<resuming::Interrupted>,
    /// The session is this process's while it is open
    /// ([`crate::session::owner`]).
    owned: Option<owner::Owned>,
    /// Another dove process has the session open: its agents may be running
    /// there, so nothing here is taken for cut off.
    elsewhere: bool,
    run_ctx: Arc<RunCtx>,
    registry: Arc<Registry>,
    child: Option<ChildState>,
    /// Prompt cache key of a subagent.
    cache_key: String,
    /// The turn's last request, to keep its cached prompt alive while the
    /// turn waits ([`Self::refresh_cache`]) and, after a turn that
    /// finished, until the next one: while agents the turn started run on
    /// and will wake this one, else for the user's next message. `None`
    /// once the next request would read nothing of it: the turn failed or
    /// was stopped, the conversation was cut or condensed, the model or
    /// the thinking changed.
    kept_warm: Option<KeptWarm>,
    /// The last reply lost DeepSeek tool-call markup it wrote as text, and
    /// made no call: the `tool-text/tool-call-as-text` guard tells the
    /// model its call failed. Holds the tool the markup named, if any.
    dsml_leaked: Option<Option<String>>,
    resume: Option<SessionInfo>,
    requested_model: Option<Arc<str>>,
    /// Its seat on the Flock bus.
    flock: Option<Arc<Member>>,
    /// Stops the agents this one runs in the background; renewed after use.
    children_abort: AbortSignal,
    /// The spawner of the agents started while this response's `task`
    /// calls streamed; the calls run with it, and what none adopted is
    /// dropped once they ran ([`Self::settle_early`]).
    early: Option<Arc<Spawner>>,
    /// The status a finished turn reports once no agent below this one is
    /// still running (until then it stays `Working`).
    held: Option<Status>,
    /// Where approvals of subagents go (the session's UI, one at a time).
    desk: Option<Arc<Desk>>,
    /// A subagent's name, shown on the approvals it asks for.
    agent_name: Option<Arc<str>>,
    /// The session a subagent belongs to (the main agent has its own).
    session_of: Option<String>,
    /// The Flock flow run this agent belongs to: the entry agent's current
    /// run, a copy's run (its spawner and budget checks read it).
    flow_run: Option<Arc<crate::flow::FlowRun>>,
    /// Triggers that fired while a run went (`Command::Fire`), run after it.
    queued_fires: VecDeque<(NodePath, TriggerPayload)>,
    /// Guards ([`crate::guards`]): this agent's, the scan of the response
    /// streaming now, pause answers that came in, and the calls the last
    /// batch ran (for the behaviour detectors).
    guards: Guards,
    scan: Option<StreamScan>,
    guard_answers: VecDeque<(Arc<str>, dove_agent_model::GuardAnswer)>,
    ran_calls: Vec<RanCall>,
    guard_problems: Vec<dove_agent_model::GuardProblem>,
    /// The user's corrections, for learned guards (the lead's).
    learner: learning::Learner,
    /// Auto effort, while the session is set to it (the main agent's).
    auto: Option<auto_effort::AutoEffort>,
}

impl Agent {
    pub(crate) fn main(
        shared: Arc<Shared>,
        options: StartOptions,
        resume: Option<SessionInfo>,
        tx: mpsc::Sender<Inbox>,
        inbox: mpsc::Receiver<Inbox>,
        emit: Emit,
    ) -> Self {
        let session = resume.as_ref().map(|info| info.id.clone());
        // A new session in an empty folder lists the installed toolchains in
        // its first message: they are looked up while the user types.
        if session.is_none() {
            crate::prompt::digest::prewarm(&options.cwd);
        }
        let name = session.as_deref().map_or_else(|| uuid::Uuid::now_v7().to_string(), str::to_owned);
        let artifacts_dir = shared.agent_dir.join("artifacts").join(&name);
        let run_ctx = Arc::new(RunCtx {
            cwd: options.cwd.clone(),
            snapshots: Arc::new(EditStore::new()),
            artifacts_dir,
            agent_dir: shared.agent_dir.clone(),
            ui: Arc::new(InboxUi(tx.clone())),
            env: Vec::new(),
            scratch: Arc::new(Scratch::for_session(&name)),
            paths: None,
            checks: Default::default(),
        });
        let owned = session.as_deref().map(|id| owner::own(&shared.agent_dir, id));
        let elsewhere = matches!(owned, Some(Err(owner::Elsewhere)));
        let flock = match session.as_deref() {
            Some(id) if elsewhere => Hub::global().join_root_beside(Some(shared.sessions.clone()), id, emit.clone()),
            id => Hub::global().join_root(Some(shared.sessions.clone()), id, emit.clone()),
        };
        let ping = tx.clone();
        flock.connect(Arc::new(move || {
            let _ = ping.send(Inbox::Flock);
        }));
        let log = Log::Store { store: shared.sessions.clone(), cwd: options.cwd.clone(), session };
        let mut agent = Self {
            policy: shared.settings.approval.for_session(),
            registry: Registry::new(emit.clone()),
            desk: Some(Desk::new(emit.clone())),
            agent_name: None,
            session_of: None,
            cwd: options.cwd,
            depth: 0,
            model: None,
            effort: None,
            local_tools: Vec::new(),
            tools: Vec::new(),
            gateway: None,
            system: Vec::new(),
            role: None,
            static_block: None,
            tools_dirty: true,
            config_generation: 0,
            config_warned: None,
            thinking_explicit: false,
            mcp: McpAllow::All,
            node: None,
            task_budget: None,
            leads: true,
            review_asked: false,
            charged: 0.0,
            tokens_counted: (0, 0),
            budget_warnings: 0,
            mcp_notes: Vec::new(),
            mcp_noted: HashMap::new(),
            skills_warned: HashSet::new(),
            log,
            inbox,
            tx,
            emit,
            headless: false,
            external_abort: None,
            parent_abort: None,
            abort: AbortSignal::default(),
            steering: VecDeque::new(),
            follow_ups: VecDeque::new(),
            held_rewind: None,
            compact_requested: false,
            retry_now: false,
            mcp_down: HashSet::new(),
            shown: Vec::new(),
            cards: Vec::new(),
            answers: VecDeque::new(),
            approval: None,
            mode_changed: false,
            ask: None,
            usage: Usage::default(),
            requests: 0,
            batches: 0,
            settled: Default::default(),
            drift: Default::default(),
            stuck: Default::default(),
            approvals_requested: 0,
            items: 0,
            revival: 0,
            call_ids: HashSet::new(),
            tool_items: HashMap::new(),
            last_compaction: None,
            carried: 0.0,
            cached: None,
            look: None,
            flock_effort: None,
            sent_with: None,
            status: None,
            plan_shown: false,
            plan: Vec::new(),
            title_wanted: resume.as_ref().is_none_or(|info| info.title.is_none()),
            closed: false,
            stop_asked: false,
            interrupted: None,
            owned: owned.and_then(Result::ok),
            elsewhere,
            run_ctx,
            child: None,
            cache_key: uuid::Uuid::now_v7().to_string(),
            kept_warm: None,
            dsml_leaked: None,
            resume,
            requested_model: options.model,
            flock: Some(flock),
            children_abort: AbortSignal::default(),
            early: None,
            held: None,
            flow_run: None,
            queued_fires: VecDeque::new(),
            guards: guarding::no_guards(shared.agent_dir.clone()),
            scan: None,
            guard_answers: VecDeque::new(),
            ran_calls: Vec::new(),
            guard_problems: Vec::new(),
            learner: learning::Learner::default(),
            auto: None,
            shared,
        };
        agent.apply_flow();
        agent
    }

    /// Take the session's Flock flow as it is now (at start, and again after
    /// `SetFlow`): in entry mode this agent is the entry node, with its
    /// tools, `task` children, MCP grant and instructions; the bus gets the
    /// flow's talk rules. Its next request rebuilds the prompt.
    pub(crate) fn apply_flow(&mut self) {
        let compiled = self.shared.flow();
        let node = compiled.entry.clone().filter(|_| compiled.mode == RunMode::Entry);
        let agent = node.as_ref().and_then(|node| compiled.agent(node));
        let mut tools = self.shared.agent_tools(&compiled, node.as_ref(), self.depth);
        if let Some(flock) = &self.flock {
            tools.extend(flock_tools(flock));
            // A user's flow names its entry agent as its node's copies would be.
            let alias = agent.filter(|_| !compiled.is_builtin()).map(|agent| default_name(&agent.def.name, 0));
            flock.set_flow(node.clone(), alias, compiled.talk.clone());
        }
        // The app's tools are the lead's; `debug` only where the flow grants it.
        let debugs = agent.is_none_or(|agent| agent.host_tools.contains(&"debug"));
        let hosted = self.shared.host_tools.iter().filter(|tool| debugs || tool.name() != "debug");
        tools.extend(hosted.map(|tool| Arc::new(Hosted(tool.clone())) as Arc<dyn Tool>));
        self.local_tools = tools;
        self.install_plan();
        self.mcp = agent.map_or(McpAllow::All, |agent| agent.mcp.clone());
        self.role = agent.filter(|agent| !agent.instructions.is_empty()).map(|agent| role_text(&agent.instructions));
        self.node = node;
        self.tools_dirty = true;
        let problems = self.init_guards();
        self.guard_problems.extend(problems);
    }

    /// The entry node's own model, when its flow pins one (the built-in
    /// flow's lead follows `roles.lead`, as Flock always did).
    fn entry_model(&self) -> Option<crate::roles::Resolved> {
        let compiled = self.shared.flow();
        if compiled.is_builtin() {
            return None;
        }
        let agent = compiled.agent(self.node.as_deref()?)?;
        agent.def.model.iter().find_map(|selector| self.shared.resolve_model(selector))
    }

    /// The entry node's effort, when its flow sets one.
    fn entry_thinking(&self) -> Option<Effort> {
        let compiled = self.shared.flow();
        compiled.agent(self.node.as_deref()?)?.def.thinking.filter(|_| !compiled.is_builtin())
    }

    pub(crate) fn child(shared: Arc<Shared>, setup: ChildSetup) -> Self {
        let (tx, inbox) = mpsc::channel();
        let revival = setup.history.len();
        let mut local_tools = setup.tools;
        if let Some(flock) = &setup.flock {
            let ping = tx.clone();
            flock.connect(Arc::new(move || {
                let _ = ping.send(Inbox::Flock);
            }));
            local_tools.extend(flock_tools(flock));
        }
        let run_ctx = Arc::new(RunCtx {
            cwd: setup.cwd.clone(),
            snapshots: setup.snapshots,
            artifacts_dir: setup.artifacts_dir,
            agent_dir: shared.agent_dir.clone(),
            ui: Arc::new(HeadlessUi),
            env: setup.env,
            scratch: setup.scratch,
            paths: setup.paths,
            checks: Default::default(),
        });
        let agent_dir = shared.agent_dir.clone();
        let mut agent = Self {
            shared,
            cwd: setup.cwd,
            depth: setup.depth,
            model: Some(setup.model),
            effort: setup.effort,
            tools: local_tools.clone(),
            gateway: None,
            local_tools,
            system: Vec::new(),
            role: Some(setup.role),
            static_block: setup.static_block,
            tools_dirty: true,
            config_generation: 0,
            config_warned: None,
            thinking_explicit: false,
            mcp: setup.mcp,
            node: setup.node,
            task_budget: setup.budget_per_task,
            leads: setup.leads,
            review_asked: false,
            charged: 0.0,
            tokens_counted: (0, 0),
            budget_warnings: 0,
            mcp_notes: Vec::new(),
            mcp_noted: HashMap::new(),
            skills_warned: HashSet::new(),
            log: Log::Memory { entries: setup.history },
            inbox,
            tx,
            emit: setup.emit,
            policy: setup.policy,
            headless: true,
            external_abort: Some(setup.abort),
            parent_abort: Some(setup.parent_abort),
            abort: AbortSignal::default(),
            steering: VecDeque::new(),
            follow_ups: VecDeque::new(),
            held_rewind: None,
            compact_requested: false,
            retry_now: false,
            mcp_down: HashSet::new(),
            shown: Vec::new(),
            cards: Vec::new(),
            answers: VecDeque::new(),
            approval: None,
            mode_changed: false,
            ask: None,
            usage: Usage::default(),
            requests: 0,
            batches: 0,
            settled: Default::default(),
            drift: Default::default(),
            stuck: Default::default(),
            approvals_requested: 0,
            items: 0,
            revival,
            call_ids: HashSet::new(),
            tool_items: HashMap::new(),
            last_compaction: None,
            carried: 0.0,
            cached: None,
            look: None,
            flock_effort: None,
            sent_with: None,
            status: None,
            plan_shown: false,
            plan: Vec::new(),
            title_wanted: false,
            closed: false,
            stop_asked: false,
            interrupted: None,
            owned: None,
            elsewhere: false,
            run_ctx,
            registry: setup.registry,
            child: Some(ChildState::default()),
            cache_key: uuid::Uuid::now_v7().to_string(),
            kept_warm: None,
            dsml_leaked: None,
            resume: None,
            requested_model: None,
            flock: setup.flock,
            children_abort: AbortSignal::default(),
            early: None,
            held: None,
            desk: setup.desk,
            agent_name: Some(setup.name),
            session_of: Some(setup.session),
            flow_run: setup.flow_run,
            queued_fires: VecDeque::new(),
            guards: guarding::no_guards(agent_dir),
            scan: None,
            guard_answers: VecDeque::new(),
            ran_calls: Vec::new(),
            guard_problems: Vec::new(),
            learner: learning::Learner::default(),
            auto: setup.auto,
        };
        agent.guard_problems = agent.init_guards();
        agent
    }

    // ===== main agent =====

    pub(crate) fn run_main(mut self, settings_warning: Option<String>) {
        self.set_status(Status::Starting);
        if let Some(warning) = settings_warning {
            self.notice(NoticeLevel::Warning, warning);
        }
        if let Some(error) = self.shared.catalog.config_error() {
            self.notice(NoticeLevel::Warning, format!("models.yml: {error}"));
        }
        self.restore();
        let problems = std::mem::take(&mut self.guard_problems);
        self.report_guard_problems(problems);
        self.flow_loaded();
        self.emit_models();
        self.emit_effort();
        self.emit_usage(None);
        self.set_status(if self.interrupted.is_some() { Status::Interrupted } else { Status::Idle });
        while !self.closed {
            let Some(message) = self.next(None) else { break };
            match message {
                Inbox::Ui(command) => self.idle_command(command),
                // A conductor runs no model: mail to it wakes nothing.
                Inbox::Flock if self.shared.flow().mode == RunMode::Conductor => {},
                Inbox::Flock => self.flock_wake(),
                Inbox::Lapsing => self.lapse(),
                Inbox::Flow => self.flow_wake(),
                other => self.background(other),
            }
            // The turn that held a rewind is over: the rewind is made now.
            if let Some((user_index, files_undone)) = self.held_rewind.take() {
                self.rewind(user_index, files_undone);
            }
            // Triggers that fired while a run went, one run each.
            while !self.closed
                && self.status != Some(Status::Working)
                && let Some((trigger, payload)) = self.queued_fires.pop_front()
            {
                self.fire(trigger, payload);
            }
        }
        // Its agents hear that the session ends before anything else ends
        // them (a stopped run fails their next request): cut off, not failed.
        self.stop_children();
        if let Some(run) = &self.flow_run {
            run.stop();
        }
        self.reject_pending();
        // Its services end with it, whoever else still holds the registry.
        self.shared.services.stop_all();
        // So is its scratch folder, though a worker may still hold it.
        self.run_ctx.scratch.remove();
        if let Some(mcp) = &self.shared.mcp {
            mcp.shutdown(MCP_SHUTDOWN);
        }
        if let Some(flock) = &self.flock {
            flock.leave();
        }
        (self.emit)(Event::Exited { code: Some(0), error: None });
    }

    /// Replay a resumed session into the UI and pick the model.
    fn restore(&mut self) {
        let mut context = SessionContext::default();
        if let Some(info) = self.resume.take() {
            // The session's own turn was cut off: the calls it left running.
            let mut cut_turn = None;
            match self.log.branch() {
                Ok(branch) => {
                    self.replay(&branch);
                    self.restore_plan(&branch);
                    self.restore_guards(&branch);
                    self.restore_suggestions(&branch);
                    self.auto = auto_effort::restore(&branch);
                    // (Elsewhere: that turn may be running in the other dove.)
                    if interrupted_turn(&branch) && !self.elsewhere {
                        let unfinished = unfinished_calls(&branch);
                        cut_turn = Some(unfinished.iter().map(|call| call.shown.clone()).collect::<Vec<String>>());
                        // Each call gets its result, so the next request is
                        // whole without dropping the calls.
                        for UnfinishedCall { id, name, .. } in unfinished {
                            let text = unran_text(Unran::Closed);
                            self.persist(EntryBody::Message {
                                message: Message::ToolResult(ToolResultMessage {
                                    tool_call_id: id,
                                    tool_name: name,
                                    content: vec![Content::Text { text, text_signature: None }],
                                    is_error: true,
                                    timestamp: now_ms(),
                                }),
                            });
                        }
                    }
                },
                Err(error) => self.notice(NoticeLevel::Error, format!("Can't read the session: {error:#}")),
            }
            // The run's agents as the bus kept them (a running one is
            // `interrupted` by now), so the Flock card comes back.
            let saved = self.flock.as_ref().map(|flock| flock.saved_agents()).unwrap_or_default();
            let found = if self.elsewhere { None } else { resuming::interrupted(cut_turn.is_some(), &saved) };
            if self.elsewhere {
                self.notice(NoticeLevel::Warning, resuming::notice_elsewhere());
            }
            let flock = self.flock.clone();
            self.registry.restore(saved, |name| flock.as_ref().map(|flock| flock.spent(name)).unwrap_or_default());
            let flow = self.shared.flow();
            match found {
                // A flow without a lead keeps no run to go on from: its
                // agents are stopped, and the chat says what to do.
                Some(_) if flow.mode == RunMode::Conductor => {
                    self.let_go();
                    self.notice(NoticeLevel::Warning, resuming::notice_unresumable(&flow.flow.name));
                },
                Some(found) => {
                    self.notice(NoticeLevel::Warning, resuming::notice(&found, &cut_turn.unwrap_or_default()));
                    self.interrupted = Some(found);
                },
                None => {},
            }
            if let Some(title) = info.title {
                (self.emit)(Event::Title(title));
            }
            self.restore_approval_mode(&info.id);
            self.restore_grants(&info.id);
            match self.log.context() {
                Ok(found) => context = found,
                Err(error) => self.notice(NoticeLevel::Error, format!("Can't rebuild the session: {error:#}")),
            }
        }
        // What the session last sent, and to which model: the first request
        // shows whether the provider still holds it.
        self.cached = context.messages.iter().rev().find_map(|message| match message {
            Message::Assistant(sent) if self.last_compaction.is_none_or(|at| sent.timestamp > at) => {
                let prompt = sent.usage.input + sent.usage.cache_read + sent.usage.cache_write;
                (prompt > 0).then(|| (format!("{}/{}", sent.provider, sent.model).into(), context.effort, prompt))
            },
            _ => None,
        });
        let resumed = self.log.session().is_some();
        if let Some(id) = self.log.session() {
            (self.emit)(Event::SessionId(id.to_string().into()));
        }
        let mut thinking = match &self.auto {
            Some(_) => Thinking::Auto,
            None if resumed => context.effort.map_or(Thinking::Off, Thinking::Level),
            None => self.shared.settings.default_thinking,
        };
        // A new chat's entry node may set its effort.
        if !resumed && let Some(level) = self.entry_thinking() {
            thinking = Thinking::Level(level);
        }
        let mut chosen = None;
        if let Some(selector) = self.requested_model.take() {
            match self.shared.resolve_model(&selector) {
                Some(found) => chosen = Some(found),
                None => self.notice(
                    NoticeLevel::Warning,
                    format!("Model `{selector}` isn't available (unknown, or no credential); using another."),
                ),
            }
        }
        // The session's model, else the entry node's (a flow that pins
        // one), else the lead's (configured, else the newest strong model of
        // the logged-in family), else anything.
        let fallback = context
            .model
            .as_deref()
            .and_then(|selector| self.shared.resolve_model(selector))
            .or_else(|| self.entry_model())
            .or_else(|| self.shared.lead_model());
        let chosen = chosen.or(fallback).or_else(|| {
            self.shared.catalog.available(&*self.shared.creds).into_iter().next().map(|model| (model, None))
        });
        match chosen {
            Some((model, suffix)) => {
                if let Some(level) = suffix {
                    thinking = level.map_or(Thinking::Off, Thinking::Level);
                }
                if thinking != Thinking::Auto {
                    self.auto = None;
                }
                self.effort = match thinking {
                    Thinking::Auto => self.auto.get_or_insert_default().level(&model),
                    other => clamp_effort(&model, other.level()),
                };
                self.model = Some(model);
            },
            None => self.notice(NoticeLevel::Error, "No model is available: sign in or add an API key.".into()),
        }
    }

    /// A resumed session runs on the approval mode it kept (its task's
    /// Ask or Always allow), it and every agent it brings back, before
    /// anything runs; the UI hears which.
    fn restore_approval_mode(&mut self, session: &str) {
        let Log::Store { store, .. } = &self.log else { return };
        let kept = match store.approval_mode(session) {
            Ok(kept) => kept.as_deref().and_then(ApprovalMode::parse),
            Err(error) => {
                log::warn!("can't read the session's approval mode: {error:#}");
                None
            },
        };
        if kept.is_some() {
            self.policy.set_session_mode(kept);
        }
        (self.emit)(Event::ApprovalMode(kept.map(|mode| mode.name().into())));
    }

    /// A resumed session allows again what its task allowed "for this task
    /// only" before the quit, it and every agent it brings back.
    fn restore_grants(&self, session: &str) {
        let Log::Store { store, .. } = &self.log else { return };
        match store.grants(session) {
            Ok(grants) => grants.iter().for_each(|grant| self.policy.grant(grant)),
            Err(error) => log::warn!("can't read what the session allowed: {error:#}"),
        }
    }

    /// Keep a grant "for this task only" with the session, so the task
    /// still has it when reopened after a quit.
    fn keep_grant(&self, grant: &str) {
        if let Log::Store { store, session: Some(id), .. } = &self.log
            && let Err(error) = store.add_grant(id, grant)
        {
            log::warn!("can't keep what the session allowed: {error:#}");
        }
    }

    /// Show a resumed branch: user, thinking and assistant items, tool calls
    /// with their results.
    fn replay(&mut self, branch: &[Entry]) {
        let results: HashMap<&str, &ToolResultMessage> = branch
            .iter()
            .filter_map(|entry| match &entry.body {
                EntryBody::Message { message: Message::ToolResult(result) } => {
                    Some((result.tool_call_id.as_str(), result))
                },
                _ => None,
            })
            .collect();
        let cards = saved_cards(branch);
        // When each replayed item happened, sent after them.
        let mut times: Vec<(ItemId, i64)> = Vec::new();
        for (at, entry) in branch.iter().enumerate() {
            match &entry.body {
                EntryBody::Message { message: Message::User(user) } => {
                    let id = self.item_id("u");
                    times.push((id.clone(), entry.created_at));
                    let (text, attachments) = split_user_content(&user.content);
                    (self.emit)(Event::ItemAdded(Item::User { id, text, attachments }));
                },
                EntryBody::Message { message: Message::Assistant(message) } => {
                    self.usage_add(&message.usage);
                    for content in &message.content {
                        match content {
                            Content::Text { text, .. } if !text.is_empty() => {
                                let id = self.item_id("a");
                                times.push((id.clone(), entry.created_at));
                                (self.emit)(Event::ItemAdded(Item::Assistant { id, text: text.clone() }));
                            },
                            Content::Thinking { thinking, .. } if !thinking.is_empty() => {
                                let id = self.item_id("t");
                                times.push((id.clone(), entry.created_at));
                                (self.emit)(Event::ItemAdded(Item::Thinking { id, text: thinking.clone() }));
                            },
                            Content::ToolCall { id, name, arguments, .. } => {
                                self.call_ids.insert(id.clone());
                                let mut item = self.tool_item(name, arguments);
                                match results.get(id.as_str()) {
                                    Some(result) => {
                                        item.status =
                                            if result.is_error { ToolStatus::Failed } else { ToolStatus::Done };
                                        item.output = tail(text_of(&result.content));
                                    },
                                    None => item.status = ToolStatus::Failed,
                                }
                                item.card = card_of(&cards, id, name, arguments).or(item.card.take());
                                times.push((item.id.clone(), entry.created_at));
                                (self.emit)(Event::ItemAdded(Item::Tool(item)));
                            },
                            _ => {},
                        }
                    }
                },
                EntryBody::Compaction { tokens_before, summary, first_kept_entry_id } => {
                    self.last_compaction = Some(entry.created_at);
                    let kept = branch[..at].iter().position(|e| e.id == *first_kept_entry_id).unwrap_or(at);
                    let kept_messages: Vec<&Message> = branch[kept..at]
                        .iter()
                        .filter_map(|e| match &e.body {
                            EntryBody::Message { message } => Some(message),
                            _ => None,
                        })
                        .collect();
                    let kept_turns = kept_messages.iter().filter(|m| matches!(m, Message::User(_))).count();
                    let after = (summary.len() as u64).div_ceil(4)
                        + kept_messages.iter().map(|message| estimate_tokens(message)).sum::<u64>();
                    (self.emit)(Event::Compaction(CompactionEvent::Done {
                        before: *tokens_before,
                        after,
                        kept_turns,
                        summary: summary.clone(),
                    }));
                },
                EntryBody::Custom { custom_type, data } if custom_type == NOTICE_ENTRY => {
                    if let Some((level, text)) = saved_notice_of(data) {
                        let id = self.item_id("notice");
                        times.push((id.clone(), entry.created_at));
                        (self.emit)(Event::ItemAdded(Item::Notice { id, level, text }));
                    }
                },
                EntryBody::Custom { custom_type, data } if custom_type == SHOWN_IMAGE_ENTRY => {
                    if let Some(image) = shown_image_from_json(data) {
                        self.show_image(image);
                    }
                },
                _ => {},
            }
        }
        if !times.is_empty() {
            (self.emit)(Event::ItemTimes(times));
        }
    }

    /// Run a turn on `input`, then each message that came in meanwhile as
    /// a turn of its own. `asked`: the user wrote it (mail from agents
    /// starts turns too).
    fn prompt(&mut self, input: UserInput, asked: bool) {
        self.turns(Opening::Input(input), asked);
    }

    /// [`Self::prompt`], from `opening`.
    fn turns(&mut self, opening: Opening, asked: bool) {
        // What was kept for the user's next message is let go as the next
        // turn begins: nothing is refreshed that its requests replace.
        self.kept_warm.take_if(|kept| kept.idle);
        if self.model.is_none() {
            let error = "No model is available: sign in or add an API key.";
            self.notice(NoticeLevel::Error, error.into());
            self.set_status(Status::Failed(error.into()));
            self.entry_settled();
            return;
        }
        let (mut opening, mut asked) = (opening, asked);
        loop {
            self.set_held(None);
            let end = self.run_turn(opening, asked);
            self.settle_early();
            let kept = self.kept_warm.take().filter(|_| end == TurnEnd::Done);
            // Follow-ups run once the turn finished; after a stop or a
            // failure they stay in the conversation without running.
            let next = if end == TurnEnd::Done && !self.closed { self.follow_ups.pop_front() } else { None };
            let status = match end {
                TurnEnd::Done => Status::Done,
                TurnEnd::Aborted => Status::Idle,
                TurnEnd::Failed(error) => Status::Failed(error.into()),
            };
            match next {
                Some(next) => {
                    self.set_status(status);
                    self.request_title();
                    opening = Opening::Input(next);
                    asked = true;
                },
                None => {
                    self.flush_queues();
                    // A turn dove's closing cut off stays open, for Resume.
                    if !self.cut_off() {
                        self.close_turn();
                    }
                    if status == Status::Done && !self.closed {
                        self.review_on_its_own();
                    }
                    self.settle(status);
                    // Held for the agents it started: their results bring
                    // the next request as surely as a running command does.
                    // Else for the user's next message.
                    self.kept_warm = if self.held.is_some() { kept } else { kept.map(KeptWarm::into_idle) };
                    self.request_title();
                    return;
                },
            }
        }
    }

    /// The lead's turn is done: the run's change so far is measured and
    /// kept (what the run's end reports), and Default team reviews a large
    /// or risky change (`subagent::policy`): its reviewer not having run
    /// this run, the reviewer starts on the change in the background. Its
    /// findings wake the lead as any agent's result does, and its next turn
    /// takes them up; the review runs once a run. Else the run notes why it
    /// didn't, for the reviewer's node.
    fn review_on_its_own(&mut self) {
        if self.child.is_some() {
            return;
        }
        let Some(run) = self.flow_run.clone() else { return };
        let measured = run.measure();
        if let Some(change) = measured.change() {
            run.note_changed(change.files);
        }
        let Some(agent) = run.unused_reviewer() else { return };
        let spawner = self.spawner();
        let (Some(change), Some(spawner)) = (measured.change().filter(|change| policy::reviews_on_its_own(change, self.review_asked)), spawner)
        else {
            // Said once a run in the chat, quietly; the node keeps why.
            if run.note_unreviewed(policy::not_reviewed(&agent, &measured))
                && let Some(note) = policy::unreviewed_notice(&measured)
            {
                self.saved_notice(NoticeLevel::Info, note);
            }
            return;
        };
        let spec = TaskSpec {
            name: None,
            agent: Some(agent.clone()),
            task: policy::review_brief(change),
            role: None,
            model: None,
            effort: None,
            output_schema: None,
            resume: None,
            isolated: false,
            merge: None,
        };
        self.saved_notice(NoticeLevel::Info, policy::review_notice(change));
        let started = spawner.spawn_batch("dove-review", "", vec![spec]);
        if let Some(error) = started.into_iter().find_map(|started| started.error) {
            self.saved_notice(NoticeLevel::Warning, format!("Default team's reviewer could not start: {error}"));
            let _ = run.note_unreviewed(format!("Nothing reviewed the lead's work: the {agent} could not start: {error}"));
        }
    }

    /// End a turn with `status`, or keep `Working` while agents it started
    /// run on (their results wake it, or the last one's end settles it).
    fn settle(&mut self, status: Status) {
        // Mail that came in as the turn ended wakes it again at once.
        let busy = |flock: &Arc<Member>| flock.running_descendants() > 0 || (flock.wakes() && flock.has_pending());
        if self.flock.as_ref().is_some_and(busy) {
            self.set_status(Status::Working);
            self.set_held(Some(status));
            // The pings that announced that mail went by during the turn.
            let _ = self.tx.send(Inbox::Flock);
        } else {
            self.stop_kept_commands();
            self.set_status(status);
            self.entry_settled();
        }
    }

    /// The task's turn is over: a command `bash` kept running for it (a
    /// server it started in the foreground, a command gone silent) ends
    /// with it rather than hold a port and a share of the machine until
    /// the session closes. A worker's turn ending leaves them to its lead.
    fn stop_kept_commands(&self) {
        if self.child.is_none() {
            self.shared.services.stop_kept();
        }
    }

    /// Stop every background agent below this one. Told nothing else, they
    /// were cut off with the session (dove closing) and can be resumed.
    fn stop_children(&mut self) {
        self.children_abort.abort();
        self.children_abort = AbortSignal::default();
    }

    /// Stop every background agent below this one on purpose (the user's
    /// Stop, this agent's own end): they stay stopped.
    fn end_children(&mut self) {
        if let Some(flock) = &self.flock {
            flock.stop_descendants();
        }
        self.stop_children();
    }

    /// Whether what ends this agent's step is dove going away, rather than
    /// a stop someone asked for: the session closed without the user
    /// stopping it, or (a worker) its parent's end reached it unannounced.
    fn cut_off(&self) -> bool {
        match &self.child {
            None => self.closed && !self.stop_asked,
            Some(_) => self.ended_from_above() && self.flock.as_ref().is_some_and(|flock| !flock.told_to_stop()),
        }
    }

    /// A subagent's parent ended it: its own abort, or its parent's signal
    /// to all its agents.
    fn ended_from_above(&self) -> bool {
        [&self.external_abort, &self.parent_abort].into_iter().flatten().any(AbortSignal::is_aborted)
    }

    /// A turn that ended on purpose where its messages alone would read as
    /// cut off (stopped or failed while a call ran, done on a reply that
    /// made calls, a prompt left unanswered) says so in the transcript: a
    /// reopened session doesn't offer to resume it.
    fn close_turn(&mut self) {
        if self.log.branch().is_ok_and(|branch| interrupted_turn(&branch)) {
            self.persist(EntryBody::Custom { custom_type: TURN_END.into(), data: Json::Null });
        }
    }

    /// A turn starts, before its prompt is saved: one dove's closing cuts
    /// off reads as such when the session reopens ([`interrupted_turn`]).
    fn open_turn(&mut self) {
        self.persist(EntryBody::Custom { custom_type: TURN_START.into(), data: Json::Null });
    }

    // ===== what dove's closing cut off =====

    /// `Command::Resume`: the session goes on from where dove's closing
    /// stopped it, as a run of its flow from On prompt (as a prompt is).
    fn resume(&mut self) {
        // Whoever asked waits for the session's status: said again where
        // nothing goes on.
        let Some(found) = self.interrupted.take() else {
            self.say_status();
            return;
        };
        if self.model.is_none() {
            self.notice(NoticeLevel::Error, "No model is available: sign in or add an API key, then resume.".into());
            self.interrupted = Some(found);
            self.say_status();
            return;
        }
        match self.prompt_trigger() {
            Some(trigger) if self.shared.flow().mode == RunMode::Entry => {
                let asked = UserInput::text(self.log.branch().map(|branch| resuming::asked(&branch)).unwrap_or_default());
                self.run_flow(trigger, asked, Some(found), None, Vec::new());
            },
            _ => self.go_on(found, ""),
        }
    }

    /// The session's status again, as it is (past [`Self::set_status`],
    /// which says it only when it changes).
    fn say_status(&self) {
        if let Some(status) = &self.status {
            (self.emit)(Event::Status(status.clone()));
        }
    }

    /// What `found` names goes on: the agents that were running, from their
    /// own transcripts, then this agent's turn if it was cut off (else it
    /// waits for them, as it did). `inputs`: what the flow's nodes before
    /// this agent handed it.
    fn go_on(&mut self, found: resuming::Interrupted, inputs: &str) {
        let (revived, failed) = self.revive();
        for (name, why) in &failed {
            self.notice(NoticeLevel::Warning, format!("@{name} could not be started again: {why}"));
        }
        let mut note = resuming::lead_note(found.turn, &revived, &failed);
        if !inputs.is_empty() {
            note = format!("{note}\n\n{inputs}");
        }
        self.persist(EntryBody::CustomMessage { custom_type: resuming::RESUMED.into(), content: note });
        match self.flow_run.clone() {
            _ if found.turn => self.turns(Opening::Resumed, false),
            // This agent's turn was over and nothing goes on: the run isn't
            // taken up past this agent, so what the flow runs after it
            // doesn't run a second time. It ends, stopped.
            Some(run) if revived.is_empty() => {
                self.notice(NoticeLevel::Warning, resuming::notice_rest_not_resumed(&self.shared.flow().flow.name));
                run.stop();
                self.set_status(Status::Idle);
                self.entry_settled();
            },
            _ => self.settle(Status::Done),
        }
    }

    /// Bring back the agents dove's closing cut off under this one: the
    /// names of those that go on, and of those that can't with why.
    fn revive(&mut self) -> (Vec<String>, Vec<(String, String)>) {
        let Some(flock) = self.flock.clone() else { return Default::default() };
        // The tasks this agent held itself are its own again.
        flock.reclaim();
        let cut = flock.take_interrupted();
        let started = match self.spawner() {
            Some(spawner) => spawner.resume(cut),
            None => Vec::new(),
        };
        // What nothing brought back stays stopped.
        self.registry.settle_interrupted();
        let mut revived = Vec::new();
        let mut failed = Vec::new();
        for agent in started {
            match agent.error {
                Some(error) => failed.push((agent.id, error)),
                None => revived.push(agent.id),
            }
        }
        (revived, failed)
    }

    /// The user went on without what dove's closing cut off (a message of
    /// their own, a rewind), or nothing can take it up: its agents are
    /// stopped, so a later restart doesn't offer them again.
    fn let_go(&mut self) {
        self.interrupted = None;
        if let Some(flock) = &self.flock {
            flock.settle_interrupted();
        }
        self.registry.settle_interrupted();
    }

    // ===== Flock flows =====

    /// The top level's On prompt: what a chat prompt fires.
    fn prompt_trigger(&self) -> Option<NodePath> {
        let compiled = self.shared.flow();
        let node = compiled.flow.graph.nodes.iter().find(|node| matches!(node.kind, dove_flow::NodeKind::OnPrompt))?;
        Some(node.id.as_str().into())
    }

    /// A chat prompt: a run of the session's flow from On prompt (the
    /// built-in flow's too: its lead is this agent).
    fn on_prompt(&mut self, input: UserInput) {
        match self.prompt_trigger() {
            Some(trigger) => self.run_flow(trigger, input, None, None, Vec::new()),
            // A flow without On prompt can't run chats (validation says so):
            // this agent answers as itself.
            None => self.prompt(input, true),
        }
    }

    /// `Command::Fire`: a run from another trigger (a PR comment, a save, a
    /// schedule), its work shown as the prompt.
    fn fire(&mut self, trigger: NodePath, payload: TriggerPayload) {
        let compiled = self.shared.flow();
        let (prefix, id) = crate::flow::run::split(&trigger);
        let known = prefix.is_empty() && compiled.flow.graph.nodes.iter().any(|node| node.id.as_str() == id && node.kind.is_trigger());
        if !known {
            self.notice(NoticeLevel::Warning, format!("The Flock flow ‘{}’ has no trigger `{trigger}`.", compiled.flow.name));
            return;
        }
        let files = payload.files.iter().map(|path| path.to_string_lossy().replace('\\', "/")).collect();
        self.run_flow(trigger, UserInput::text(payload.text), None, payload.data, files);
    }

    /// A run from `trigger` with `input`. In entry mode the run's token
    /// reaches this agent (after any nodes before it, whose outputs come as
    /// an `# Inputs` block) and its turn is the run's; in conductor mode
    /// this agent runs no model: the flow runs, a follow-up steers its
    /// agents, and the report is the answer. `resumed` (entry mode only):
    /// nothing new was asked, the run is what dove's closing cut off going
    /// on ([`Self::go_on`]) and `input` the prompt it was working on; it
    /// starts at this agent, so the nodes before it don't run again.
    fn run_flow(
        &mut self,
        trigger: NodePath,
        input: UserInput,
        mut resumed: Option<resuming::Interrupted>,
        data: Option<Json>,
        mut files: Vec<String>,
    ) {
        let compiled = self.shared.flow();
        let entry = compiled.mode == RunMode::Entry;
        self.stop_asked = false;
        let mut text = input.text.clone();
        if !entry {
            // A follow-up after a run: the run before reported this.
            let last = self.last_assistant_text();
            if !last.trim().is_empty() {
                text = format!("{}\n\n# Last run's report\n{}", text.trim_end(), last.trim());
            }
            self.kept_warm = None;
            self.open_turn();
            self.add_user_input(input.clone());
        }
        files.extend(input.attachments.iter().map(|attachment| attachment.path.to_string_lossy().replace('\\', "/")));
        let payload = Payload { from: None, text, data, files, ok: None };
        let run = FlowRun::new(compiled, trigger, payload, self.run_cx());
        // The run dove's closing cut off, read before this one is saved.
        let cut = resumed.as_ref().and_then(|_| self.cut_run());
        if let Some(cut) = cut.as_ref().filter(|cut| cut.cost_usd > 0.) {
            run.charge(None, cut.cost_usd);
        }
        // What the run changes is measured from the tree it (or the run it
        // takes up) began with.
        run.measure_from(cut.as_ref().and_then(|cut| cut.base.clone()));
        self.flow_run = Some(run.clone());
        if let Some(flock) = &self.flock {
            flock.set_flow_run(Some(run.id.clone()));
        }
        if !entry {
            self.bind_run_session(&run);
        }
        let Some(spawner) = self.spawner() else {
            self.notice(NoticeLevel::Error, "This agent can't start agents, so it can't run a flow.".into());
            if resumed.is_some() {
                self.interrupted = resumed;
                self.say_status();
            }
            return;
        };
        self.set_status(Status::Working);
        match resumed {
            Some(_) => {
                run.start_at_entry(Spawner::clone(&spawner));
                if let Some(cut) = &cut {
                    self.carry_cut(&run, cut);
                }
            },
            None => run.start(Spawner::clone(&spawner)),
        }
        loop {
            if entry {
                match run.entry_wait() {
                    EntryWait::Arrived(inputs) => {
                        match resumed.take() {
                            Some(found) => self.go_on(found, &inputs),
                            None => {
                                let input = match inputs.is_empty() {
                                    true => input,
                                    false => UserInput { text: format!("{}\n\n{inputs}", input.text.trim_end()), ..input },
                                };
                                self.prompt(input, true);
                            },
                        }
                        self.bind_run_session(&run);
                        return;
                    },
                    EntryWait::Ended => break,
                    EntryWait::Pending => {},
                }
            }
            if run.settled() {
                break;
            }
            match self.next(None) {
                Some(Inbox::Ui(command)) => self.conductor_command(command, &run),
                Some(Inbox::Flow | Inbox::Flock) => {},
                Some(other) => self.background(other),
                None => {
                    self.stop_children();
                    run.stop();
                    return;
                },
            }
            if self.closed {
                // Closed on purpose (stopped first): the run is over.
                if !self.cut_off() {
                    self.close_turn();
                }
                return;
            }
        }
        if let Some(found) = resumed {
            // The run ended before its agent: nothing went on.
            self.bind_run_session(&run);
            self.interrupted = Some(found);
            self.set_status(Status::Interrupted);
            return;
        }
        if entry {
            // The run ended before its agent (a declined Ask me first): the
            // prompt stays in the chat.
            self.add_user_input(input);
            self.bind_run_session(&run);
        }
        self.conducted(&run);
        // The run is over, whatever its transcript ends on.
        self.close_turn();
        // Prompts that came while it ran start the next runs.
        while !self.closed
            && let Some(next) = self.follow_ups.pop_front()
        {
            self.on_prompt(next);
        }
    }

    /// A command while a run that this agent conducts goes.
    fn conductor_command(&mut self, command: Command, run: &Arc<FlowRun>) {
        match command {
            // A follow-up steers the agents the flow started; with none of
            // them running it waits for the next run.
            Command::Prompt { text, attachments } | Command::Steer { text, attachments } => {
                let targets = run.steer_targets();
                match self.flock.clone() {
                    Some(flock) if !targets.is_empty() => {
                        let body = bus_body(&text, &attachments);
                        for target in &targets {
                            if let Err(error) = flock.send(Some(target), &body, None, false, &[]) {
                                self.notice(NoticeLevel::Warning, error);
                            }
                        }
                        self.add_user_input(UserInput { text, attachments });
                    },
                    _ => {
                        (self.emit)(Event::Deferred(Deferred::NextRun { text: text.clone() }));
                        self.follow_ups.push_back(UserInput { text, attachments });
                    },
                }
            },
            // The agents are told first: one that ends as the run stops is
            // stopped, not cut off.
            Command::Cancel => {
                self.stop_asked = true;
                self.end_children();
                run.stop();
            },
            Command::Close => {
                self.closed = true;
                self.stop_children();
                run.stop();
            },
            command => self.busy_command(command),
        }
    }

    /// A run that this agent conducted finished: its report is the answer.
    fn conducted(&mut self, run: &Arc<FlowRun>) {
        self.stop_kept_commands();
        let Some(report) = run.report() else {
            self.set_status(Status::Idle);
            return;
        };
        let answer = report.summary.trim();
        if !answer.is_empty() {
            let answer = answer.to_owned();
            self.add_answer(answer);
        }
        let status = match report.outcome {
            RunOutcome::Success => Status::Done,
            RunOutcome::Failure(reason) => Status::Failed(reason),
            RunOutcome::Stopped => Status::Idle,
        };
        self.set_status(status);
        self.request_title();
    }

    /// The run's answer in the chat, kept in the transcript as the
    /// session's (an entry agent of a flow picked later reads it).
    fn add_answer(&mut self, text: String) {
        let id = self.item_id("a");
        (self.emit)(Event::ItemAdded(Item::Assistant { id, text: text.clone() }));
        if let Some(model) = &self.model {
            let message = AssistantMessage {
                content: vec![Content::Text { text, text_signature: None }],
                usage: Usage::default(),
                stop_reason: StopReason::Stop,
                error_message: None,
                ..failed_message(model, StopReason::Stop, "")
            };
            self.persist(EntryBody::Message { message: Message::Assistant(message) });
        }
    }

    /// The entry agent is done for this run (its turn ended and nothing it
    /// started still runs): the run goes on from its `then`.
    fn entry_settled(&mut self) {
        let Some(run) = self.flow_run.clone() else { return };
        if run.mode() != RunMode::Entry || self.child.is_some() {
            return;
        }
        self.bind_run_session(&run);
        let ok = self.status == Some(Status::Done);
        run.entry_done(EntryOutcome { ok, answer: self.last_assistant_text() });
    }

    /// The run is saved with the session (once the session exists).
    fn bind_run_session(&self, run: &FlowRun) {
        if let Some(id) = self.log.session() {
            run.bind_session(id);
        }
    }

    /// What a run of this session needs of it.
    fn run_cx(&self) -> RunCx {
        let ping = self.tx.clone();
        RunCx {
            shared: self.shared.clone(),
            emit: self.emit.clone(),
            desk: self.desk.clone(),
            post: !matches!(self.shared.flow_choice(), FlowChoice::TestRun { post: false, .. }),
            cwd: self.cwd.clone(),
            wake: Arc::new(move || {
                let _ = ping.send(Inbox::Flow);
            }),
            conversation: Arc::from(self.conversation_text()),
        }
    }

    /// The chat so far as plain text ("You: …" / "Dove: …"), for agent
    /// nodes that get "The task's conversation".
    fn conversation_text(&self) -> String {
        let messages = self.log.context().map(|context| context.messages).unwrap_or_default();
        let mut out = String::new();
        for message in &messages {
            let (who, text) = match message {
                dove_llm::Message::User(user) => ("You", text_of(&user.content)),
                dove_llm::Message::Assistant(reply) => ("Dove", text_of(&reply.content)),
                dove_llm::Message::ToolResult(_) => continue,
            };
            if !text.trim().is_empty() {
                out.push_str(&format!("{who}: {}\n\n", text.trim()));
            }
        }
        out
    }

    /// `Command::SetFlow`: the session runs `choice` from its next prompt;
    /// the chat keeps its history.
    fn set_flow(&mut self, choice: FlowChoice) {
        let (flow, warning) = self.shared.choose_flow(choice, &self.cwd);
        if let Some(id) = self.log.session()
            && let Err(error) = self.shared.sessions.set_session_flow(id, &flow.compiled.flow, flow.chosen_by)
        {
            log::warn!("can't keep session {id}'s Flock flow: {error:#}");
        }
        self.shared.set_flow(flow.compiled, flow.chosen_by, flow.choice);
        self.flow_run = None;
        self.apply_flow();
        if let Some(warning) = warning {
            self.notice(NoticeLevel::Warning, warning);
        }
        self.flow_loaded();
    }

    /// `FlowEvent::Loaded` for the flow the session runs, and a resumed
    /// chat's last run as it ended: its nodes' states, then its
    /// `RunFinished` when it had finished (a run stopped reads stopped).
    fn flow_loaded(&mut self) {
        (self.emit)(Event::Flow(self.shared.flow_loaded()));
        let Some(id) = self.log.session() else { return };
        match self.shared.sessions.last_flow_run(id) {
            Ok(Some(saved)) => {
                let run: dove_agent_model::RunId = saved.run.into();
                for (node, state) in crate::flow::run::saved_nodes(&saved.nodes) {
                    (self.emit)(Event::Flow(FlowEvent::Node { run: run.clone(), node, state, detail: None }));
                }
                if let Some(outcome) = saved.outcome.as_deref().and_then(crate::flow::run::saved_outcome) {
                    let files = saved.files;
                    (self.emit)(Event::Flow(FlowEvent::RunFinished { run, outcome, cost_usd: saved.cost_usd, duration_ms: saved.duration_ms, files }));
                }
            },
            Ok(None) => {},
            Err(error) => log::warn!("can't read session {id}'s last flow run: {error:#}"),
        }
    }

    /// The session's last run when dove's closing cut it off (it never
    /// ended): the run a resume takes up.
    fn cut_run(&self) -> Option<crate::session::store::SavedRun> {
        let id = self.log.session()?;
        match self.shared.sessions.last_flow_run(id) {
            Ok(saved) => saved.filter(|cut| cut.outcome.is_none()),
            Err(error) => {
                log::warn!("can't read session {id}'s last flow run: {error:#}");
                None
            },
        }
    }

    /// A run that takes up `cut` goes on from what it did: its spend (and
    /// its budget) goes on from what it spent, not from $0 (`run_flow`),
    /// and its agents that ended before the relaunch and its finished
    /// nodes count in `run` ([`FlowRun::carry`]).
    fn carry_cut(&self, run: &FlowRun, cut: &crate::session::store::SavedRun) {
        let saved = self.flock.as_ref().map(|flock| flock.saved_agents()).unwrap_or_default();
        let ended: Vec<(String, String, NodeState)> = saved
            .into_iter()
            .filter(|agent| agent.updated_at >= cut.started_at)
            .filter_map(|agent| {
                let end = match agent.status.as_str() {
                    "done" => NodeState::Done,
                    "failed" => NodeState::Failed("failed".into()),
                    "stopped" => NodeState::Failed("stopped".into()),
                    _ => return None,
                };
                Some((agent.name, agent.agent, end))
            })
            .collect();
        run.carry(&cut.nodes, &ended);
    }

    /// `Command::SetRunBudget` for the session's run.
    fn set_run_budget(&mut self, run: &str, limit_usd: Option<f64>) {
        match &self.flow_run {
            Some(current) if &*current.id == run => current.set_budget(limit_usd),
            _ => log::info!("flow: no run `{run}` to set the budget of"),
        }
    }

    /// The run moved on while this agent idles: a retry back-edge into it
    /// is its next turn.
    fn flow_wake(&mut self) {
        let Some(instruction) = self.flow_run.as_ref().and_then(|run| run.take_entry_retry()) else { return };
        self.prompt(UserInput::text(instruction), false);
    }

    /// Stop the session's run, if one goes.
    fn stop_run(&mut self) {
        if let Some(run) = &self.flow_run
            && !run.settled()
        {
            run.stop();
        }
    }

    fn idle_command(&mut self, command: Command) {
        match command {
            Command::Prompt { text, attachments } | Command::Steer { text, attachments } => {
                self.on_prompt(UserInput { text, attachments })
            },
            Command::Compact => self.compact_now(true),
            Command::SetModel { model } => self.set_model(&model),
            Command::SetThinking { level } => self.set_thinking(level.as_deref()),
            Command::Rewind { user_index, files_undone } => self.rewind(user_index, files_undone),
            Command::SetWake { wake } => {
                self.set_wake(wake);
                self.flock_wake();
            },
            Command::SetApprovalMode { mode } => self.set_approval_mode(mode.as_deref()),
            command @ (Command::Answer { .. } | Command::Message { .. }) => self.speak(command),
            Command::Close => {
                self.closed = true;
                self.stop_children();
            },
            // Stops the background agents a finished turn left running.
            Command::Cancel => {
                self.end_children();
                self.stop_run();
                self.kept_warm = None;
                if self.held.is_some() {
                    self.held = Some(Status::Idle);
                }
            },
            Command::Resume => self.resume(),
            Command::StopWorker { name, reason } => self.stop_worker(&name, reason),
            Command::StopCall { agent, item } => {
                self.shared.stops.stop(agent.as_deref(), &item);
            },
            Command::Hold { agent, held } => self.shared.hold.set(agent.as_deref(), held),
            Command::HoldForBudget { held } => self.shared.hold.set_budget(held),
            // A worker's relayed approval, or an answer to a dialog that is gone.
            Command::Respond { approval, option } => {
                if let Some(desk) = &self.desk {
                    desk.answer(&approval, &option);
                }
            },
            Command::SetFlow { flow } => self.set_flow(flow),
            Command::Fire { trigger, payload } => self.fire(trigger, payload),
            Command::SetRunBudget { run, limit_usd } => self.set_run_budget(&run, limit_usd),
            // A worker's guard pause (the lead's own only wait during a turn).
            Command::GuardAnswer { approval, answer } => {
                if let Some(desk) = &self.desk {
                    desk.answer_guard(&approval, &answer);
                }
            },
        }
    }

    /// A command while a turn runs.
    fn busy_command(&mut self, command: Command) {
        match command {
            // Never interrupts: it runs after the turn (pending approvals
            // stay pending).
            Command::Prompt { text, attachments } => self.follow_ups.push_back(UserInput { text, attachments }),
            // Delivered at the next step boundary; a pending dialog is
            // declined so the turn reaches it.
            Command::Steer { text, attachments } => {
                // A steer that denies a pending approval is its reason.
                self.learner.steer_denied = self.approval.is_some();
                self.deny_pending();
                self.steering.push_back(UserInput { text, attachments });
            },
            Command::Compact => self.compact_requested = true,
            Command::Cancel => {
                self.stop_asked = true;
                self.abort.abort();
                self.end_children();
                self.stop_run();
            },
            // Nothing is cut off while a turn runs; one waiting out a
            // provider error retries now ("Retry now").
            Command::Resume => self.retry_now = true,
            Command::Respond { approval, option } => {
                if !self.desk.as_ref().is_some_and(|desk| desk.answer(&approval, &option)) {
                    self.answers.push_back((approval, option));
                }
            },
            Command::SetModel { model } => self.set_model(&model),
            Command::SetThinking { level } => self.set_thinking(level.as_deref()),
            // Stopping already (Retry or Save and resend stop it first):
            // the rewind waits for the turn to be over.
            Command::Rewind { user_index, files_undone } if self.abort.is_aborted() => self.held_rewind = Some((user_index, files_undone)),
            Command::Rewind { .. } => {
                self.notice(NoticeLevel::Warning, "Can't rewind while the agent is working; stop it first.".into())
            },
            Command::SetWake { wake } => self.set_wake(wake),
            Command::SetApprovalMode { mode } => self.set_approval_mode(mode.as_deref()),
            Command::StopWorker { name, reason } => self.stop_worker(&name, reason),
            Command::StopCall { agent, item } => {
                self.shared.stops.stop(agent.as_deref(), &item);
            },
            Command::Hold { agent, held } => self.shared.hold.set(agent.as_deref(), held),
            Command::HoldForBudget { held } => self.shared.hold.set_budget(held),
            command @ (Command::Answer { .. } | Command::Message { .. }) => self.speak(command),
            Command::Close => {
                self.closed = true;
                self.abort.abort();
                self.stop_children();
            },
            Command::SetFlow { .. } => {
                self.notice(NoticeLevel::Warning, "Switch Flock flows after this turn.".into())
            },
            Command::Fire { trigger, payload } => self.queued_fires.push_back((trigger, payload)),
            Command::SetRunBudget { run, limit_usd } => self.set_run_budget(&run, limit_usd),
            Command::GuardAnswer { approval, answer } => {
                if !self.desk.as_ref().is_some_and(|desk| desk.answer_guard(&approval, &answer)) {
                    self.guard_answers.push_back((approval, answer));
                }
            },
        }
    }

    /// The user stops worker `name`'s turn, `reason` being its result: this
    /// agent's own when it is `name`, else it goes to `name` (a worker
    /// running anywhere in the session).
    fn stop_worker(&mut self, name: &str, reason: String) {
        if let Some(child) = &mut self.child
            && self.agent_name.as_deref() == Some(name)
        {
            child.stopped = Some(reason);
            if let Some(flock) = &self.flock {
                flock.stopping();
            }
            self.abort.abort();
            self.end_children();
        } else if !self.registry.stop_turn(name, reason) {
            log::info!("flock: no running agent `{name}` to stop");
        }
    }

    /// Anything that isn't the current wait's business.
    fn background(&mut self, message: Inbox) {
        match message {
            Inbox::Ui(command) => self.busy_command(command),
            Inbox::Title(title) => self.set_title(title),
            // The prefix stays frozen; late tools are announced instead.
            Inbox::Mcp(McpChange::ToolsChanged { server }) => self.note_late_mcp_tools(&server),
            Inbox::Mcp(McpChange::Status { server, status: McpStatus::Failed(error) }) => {
                self.mcp_down.insert(server.clone());
                self.notice(NoticeLevel::Warning, format!("MCP server `{server}` failed: {error}"))
            },
            // Dropped mid-session: said once (each try to reach it again
            // drops it anew) until it answers again.
            Inbox::Mcp(McpChange::Status { server, status: McpStatus::Disconnected(why) }) => {
                if self.mcp_down.insert(server.clone()) {
                    self.notice(NoticeLevel::Warning, format!("MCP server `{server}` stopped answering: {why}"));
                }
            },
            Inbox::Mcp(McpChange::Status { server, status: McpStatus::Connected }) => {
                self.mcp_down.remove(&server);
            },
            Inbox::Mcp(McpChange::Status { server, status: McpStatus::NeedsSignIn }) => {
                self.notice(NoticeLevel::Info, format!("{server} needs sign-in — Settings → MCP"))
            },
            Inbox::Mcp(McpChange::Status { server, status: McpStatus::NeedsApproval }) => self.notice(
                NoticeLevel::Info,
                format!("This project's MCP server `{server}` runs a command on your machine; allow it in Settings → MCP to use it"),
            ),
            Inbox::Mcp(McpChange::Status { .. }) => {},
            // `ask` outside a batch (a tool thread that outlived its turn).
            Inbox::Ask { reply, .. } => {
                let _ = reply.send(None);
            },
            // A detached stream or an abandoned tool; Flock mail waits for
            // the next step boundary; a prompt lapses only on the idle loop.
            Inbox::Stream(..)
            | Inbox::ToolDone { .. }
            | Inbox::ToolProgress { .. }
            | Inbox::ToolCard { .. }
            | Inbox::Flock
            | Inbox::Lapsing
            | Inbox::Flow => {},
            // What a refresh of the cached prompt read counts like any
            // request; the next usage report carries it (one sent now would
            // have to guess the context while a tool call is still open).
            Inbox::Refreshed(mut message) => {
                if let Some(model) = self.model.clone() {
                    self.account_aside(&model, &mut message);
                    // Keeping the conversation cached through a wait is carrying it too.
                    let usage = &message.usage;
                    let prompt = usage.input + usage.cache_read + usage.cache_write;
                    let settings = self.shared.live_settings().compaction;
                    self.carried += carry_cost(usage, prompt, condensed_tokens(self.fixed_tokens(), &settings), &model);
                }
            },
            Inbox::Learned { suggestion, replies } => self.learned(suggestion, replies),
        }
    }

    /// Messages queued when the turn ended early still belong to the
    /// conversation (the UI shows them): keep them without running.
    fn flush_queues(&mut self) {
        let queued: Vec<UserInput> = self.steering.drain(..).chain(self.follow_ups.drain(..)).collect();
        if !queued.is_empty() {
            // They show as the user's like any other: say they were not read.
            (self.emit)(Event::Deferred(Deferred::Unread { messages: queued.len() }));
        }
        for input in queued {
            self.add_user_input(input);
        }
    }

    /// Condense between turns, then run what was sent meanwhile. `manual`:
    /// `Command::Compact` asked for it.
    fn compact_now(&mut self, manual: bool) {
        let Some(model) = self.model.clone() else {
            let error = "No model is selected.".to_owned();
            (self.emit)(Event::Compaction(CompactionEvent::Failed { error }));
            return;
        };
        let before = self.status.clone();
        // The prompt kept for the user's next message is not what the
        // condensed conversation's next request reads.
        self.kept_warm.take_if(|kept| kept.idle);
        self.abort = AbortSignal::default();
        self.set_status(Status::Working);
        self.compact(&model, manual, true);
        self.compact_requested = false;
        let next = self.steering.pop_front().or_else(|| self.follow_ups.pop_front());
        match next {
            Some(next) if !self.closed => self.prompt(next, true),
            _ => self.set_status(before.filter(|status| *status != Status::Working).unwrap_or(Status::Idle)),
        }
    }

    /// The prompt kept for a quiet conversation has had its refreshes and
    /// the provider lets go of it: the user's next message will send the
    /// whole conversation again, at the cache-write price. When that makes
    /// condensing pay ([`pays_to_compact`], with the conversation counted
    /// as sent again), condense now, while the provider still reads the
    /// conversation from its cache: what is sent again is then the notes.
    fn lapse(&mut self) {
        let (Some(model), Ok(context)) = (self.model.clone(), self.log.context()) else { return };
        let settings = self.shared.live_settings().compaction;
        let tokens = self.context_tokens(&context.messages);
        let condensed = condensed_tokens(self.fixed_tokens(), &settings);
        let resent = carry_cost(&Usage { cache_write: tokens, ..Usage::default() }, tokens, condensed, &model);
        if pays_to_compact(tokens, self.carried + resent, condensed, &model, &settings) {
            self.compact_now(false);
        }
    }

    fn set_model(&mut self, selector: &str) {
        let Some((model, suffix)) = self.shared.resolve_model(selector) else {
            self.notice(NoticeLevel::Warning, format!("Model `{selector}` isn't available (unknown, or no credential)."));
            return;
        };
        let id = model_id(&model);
        self.model = Some(model.clone());
        match suffix {
            Some(level) => self.apply_thinking(level.map_or(Thinking::Off, Thinking::Level)),
            None if self.auto.is_some() => self.apply_thinking(Thinking::Auto),
            None => {
                let effort = self.effort.or(self.shared.live_settings().default_thinking.level());
                self.effort = clamp_effort(&model, effort);
            },
        }
        // The prompt kept for the old model is of no use to the next request.
        self.kept_warm = None;
        self.flock_presence();
        // The role list in the lead's prompt is anchored on its model.
        self.tools_dirty = true;
        if self.log.session().is_some() {
            self.persist(EntryBody::ModelChange { model: id.to_string() });
            self.persist(EntryBody::ThinkingLevelChange { level: self.effort });
        }
        self.emit_models();
        self.emit_effort();
    }

    fn set_thinking(&mut self, level: Option<&str>) {
        let thinking = match level.map(str::trim) {
            None | Some("") => Thinking::Off,
            Some(name) => match Thinking::parse(name) {
                Some(thinking) => thinking,
                None => {
                    self.notice(NoticeLevel::Warning, format!("Unknown thinking level `{name}`."));
                    return;
                },
            },
        };
        let wanted = thinking.level();
        self.apply_thinking(thinking);
        let effort = self.effort;
        if wanted.is_some() && effort != wanted {
            let name = self.model.as_ref().map_or_else(String::new, |model| model.name.to_string());
            let shown = effort.map_or_else(|| "off".to_owned(), effort_name);
            self.notice(NoticeLevel::Warning, format!("{name} doesn't support that level; thinking is {shown}."));
        }
        // A request at another effort reads little of the prompt kept for this one.
        self.kept_warm = None;
        self.thinking_explicit = true;
        if self.log.session().is_some() {
            self.persist(EntryBody::ThinkingLevelChange { level: effort });
        }
    }

    /// Set how the session thinks: a fixed level (or off) replaces Auto;
    /// Auto starts at its low level unless it runs already (an escalated
    /// one stays at high). Starting and leaving Auto are saved.
    fn apply_thinking(&mut self, thinking: Thinking) {
        let was_auto = self.auto.is_some();
        self.effort = match thinking {
            Thinking::Auto => {
                let auto = self.auto.get_or_insert_default();
                self.model.as_ref().and_then(|model| auto.level(model))
            },
            fixed => {
                self.auto = None;
                match &self.model {
                    Some(model) => clamp_effort(model, fixed.level()),
                    None => fixed.level(),
                }
            },
        };
        if self.log.session().is_some() {
            match (was_auto, self.auto.is_some()) {
                (false, true) => self.persist(auto_effort::on_entry(self.effort)),
                (true, false) => self.persist(auto_effort::off_entry()),
                _ => {},
            }
        }
        self.emit_effort();
    }

    /// The session's effort, for the UI's indicator (the main agent's).
    fn emit_effort(&mut self) {
        if self.child.is_some() {
            return;
        }
        (self.emit)(Event::Effort(EffortInfo {
            level: self.effort.map(|effort| effort_name(effort).into()),
            auto: self.auto.is_some(),
            escalated: self.auto.as_ref().and_then(|auto| auto.escalated()).map(auto_effort::Escalation::text),
        }));
    }

    /// At a step boundary: an Auto session whose task proved hard goes to
    /// high, once, from the next request on.
    fn escalate_if_due(&mut self) {
        let Some(due) = self.auto.as_mut().and_then(auto_effort::AutoEffort::take_due) else { return };
        let from = self.effort;
        let to = match (&self.auto, &self.model) {
            (Some(auto), Some(model)) => auto.level(model),
            _ => from,
        };
        log::info!("auto effort: {from:?} → {to:?}: {}", due.text());
        self.effort = to;
        if to != from {
            // A request at another effort reads little of the prompt kept for this one.
            self.kept_warm = None;
            self.persist(EntryBody::ThinkingLevelChange { level: to });
        }
        self.persist(auto_effort::escalated_entry(&due, from, to, self.requests));
        let shown = to.map_or_else(|| "off".to_owned(), effort_name);
        self.notice(NoticeLevel::Info, format!("Thinking harder from here ({shown}): {}.", due.text()));
        self.emit_effort();
    }

    /// At a turn boundary: if `config.json` changed, take its approvals
    /// (from the next tool call; session grants stay) and, unless this
    /// session picked a level itself, its thinking (from the next request).
    /// Roles, routing and compaction are read where they're used. Nothing
    /// here touches the system prompt or the tool list.
    fn sync_config(&mut self) {
        let (generation, warning) = self.shared.reload_config();
        if let Some(warning) = warning
            && self.child.is_none()
            && self.config_warned != Some(generation)
        {
            self.config_warned = Some(generation);
            self.notice(NoticeLevel::Warning, format!("{warning}; keeping the previous settings."));
        }
        if generation == self.config_generation {
            return;
        }
        self.config_generation = generation;
        let live = self.shared.live_settings();
        self.policy.mode = live.approval.mode;
        self.policy.per_tool = live.approval.per_tool;
        self.policy.rules = live.approval.rules;
        if self.child.is_none() && !self.thinking_explicit {
            self.apply_thinking(live.default_thinking);
        }
    }

    /// Back to just before the `user_index`th user message of the branch.
    /// Files the left-behind part changed stay changed, unless the user
    /// put them back (`files_undone`): a branch summary at the new position
    /// says which.
    fn rewind(&mut self, user_index: usize, files_undone: bool) {
        let Log::Store { store, session: Some(id), .. } = &self.log else {
            self.notice(NoticeLevel::Warning, "Nothing to rewind yet.".into());
            return;
        };
        let (store, id) = (store.clone(), id.clone());
        let result = (|| -> anyhow::Result<Option<String>> {
            let users = store.user_messages_on_branch(&id)?;
            let Some((entry, _)) = users.into_iter().nth(user_index) else { return Ok(None) };
            let branch = store.branch(&id)?;
            let Some(at) = branch.iter().position(|e| e.id == entry) else { return Ok(None) };
            let found = &branch[at];
            // The message's own text, without its attachment markers.
            let text = match &found.body {
                EntryBody::Message { message: Message::User(user) } => split_user_content(&user.content).0,
                _ => String::new(),
            };
            let left = if files_undone {
                None
            } else {
                abandoned_edits(branch[at..].iter().filter_map(|e| match &e.body {
                    EntryBody::Message { message } => Some(message),
                    _ => None,
                }))
            };
            store.set_leaf(&id, found.parent_id.as_deref())?;
            if let (Some(summary), Some(old_leaf)) = (left, branch.last()) {
                store.append(&id, EntryBody::BranchSummary { from_id: old_leaf.id.clone(), summary })?;
            }
            Ok(Some(text))
        })();
        match result {
            Ok(Some(text)) => {
                self.last_compaction = self.log.branch().ok().and_then(|branch| {
                    branch.iter().rev().find(|e| matches!(e.body, EntryBody::Compaction { .. })).map(|e| e.created_at)
                });
                self.cached = None;
                self.kept_warm = None;
                // The title came from the first message, which is gone: the
                // one sent in its place titles the session again (a name
                // you gave it stays).
                if user_index == 0 {
                    self.title_wanted = true;
                }
                (self.emit)(Event::Rewound { user_index, text });
                // The user took the conversation elsewhere.
                if self.interrupted.is_some() {
                    self.let_go();
                    self.set_status(Status::Idle);
                }
            },
            Ok(None) => self.notice(NoticeLevel::Warning, format!("There is no user message {} to rewind to.", user_index + 1)),
            Err(error) => self.notice(NoticeLevel::Warning, format!("Can't rewind: {error:#}")),
        }
    }

    /// Title the session from its first prompt as soon as it is saved, or,
    /// when that prompt had no text, after a later turn (the `@titles`
    /// role's model, else `@runner`'s, else the current one), on a thread
    /// of its own. The input is the first prompt with text, without its
    /// attachment markers.
    fn request_title(&mut self) {
        if !self.title_wanted || self.log.session().is_none() {
            return;
        }
        let Ok(context) = self.log.context() else { return };
        let Some(first) = context.messages.iter().find_map(|message| match message {
            Message::User(user) => Some(split_user_content(&user.content).0).filter(|text| !text.trim().is_empty()),
            _ => None,
        }) else {
            return;
        };
        self.title_wanted = false;
        let model = self
            .shared
            .resolve_model_for("@titles,@runner", self.model.as_ref())
            .map(|(model, _)| model)
            .or_else(|| self.model.clone());
        let Some(model) = model else { return };
        let (providers, creds, tx) = (self.shared.providers.clone(), self.shared.creds.clone(), self.tx.clone());
        // What the title cost is kept aside, where Settings › Spending reads it.
        let keep = match &self.log {
            Log::Store { store, session: Some(id), .. } => Some((store.clone(), id.clone())),
            _ => None,
        };
        let spawned = thread::Builder::new().name("dove-agent-title".into()).spawn(move || {
            let Ok(Some(auth)) = creds.resolve(&model.provider) else { return };
            let Some(provider) = providers.get(model.api) else { return };
            let context = Context { system: vec![TITLE_PROMPT.to_owned()], messages: title_messages(&first), tools: Vec::new() };
            let options = StreamOptions { max_tokens: Some(1024), ..StreamOptions::default() };
            let mut reply = None;
            provider.stream(&model, &context, &options, &auth, &mut |event| {
                if let StreamEvent::Done(message) = event {
                    reply = Some(message);
                }
                ControlFlow::Continue(())
            });
            if let (Some((store, id)), Some(message)) = (&keep, &mut reply)
                && usage_tokens(&message.usage) > 0
            {
                if message.usage.cost.total == 0.0 {
                    price(&model, &mut message.usage);
                }
                if let Err(error) = store.record_aside(Some(id), "title", message) {
                    log::warn!("can't keep what session {id}'s title cost: {error:#}");
                }
            }
            if let Some(message) = reply.filter(|m| !matches!(m.stop_reason, StopReason::Error | StopReason::Aborted))
                && let Some(title) = parse_title(&text_of(&message.content))
            {
                let _ = tx.send(Inbox::Title(title));
            }
        });
        if let Err(error) = spawned {
            log::warn!("can't start the title thread: {error}");
        }
    }

    /// A generated title, unless you named the session: yours stays.
    fn set_title(&mut self, title: String) {
        if let Log::Store { store, session: Some(id), .. } = &self.log {
            match store.set_title(id, &title, true) {
                Ok(true) => {},
                Ok(false) => return,
                Err(error) => log::warn!("can't save the session title: {error:#}"),
            }
        }
        (self.emit)(Event::Title(title));
    }

    fn emit_models(&mut self) {
        let available = self
            .shared
            .catalog
            .available(&*self.shared.creds)
            .iter()
            .map(|model| ModelInfo { id: model_id(model), name: model.name.clone(), provider: Some(model.provider.clone()) })
            .collect();
        (self.emit)(Event::Models { current: self.model.as_ref().map(model_id), available });
    }

    // ===== subagents =====

    /// Run the subagent on `assignment` to its end. `below`: the agents it
    /// had started that dove's closing cut off with it, which go on first
    /// (`Command::Resume` on its session brought it back).
    pub(crate) fn run_child(mut self, assignment: String, below: Vec<SavedAgent>) -> ChildOutcome {
        self.set_status(Status::Working);
        let problems = std::mem::take(&mut self.guard_problems);
        self.report_guard_problems(problems);
        // A revived agent's firings still count (`once` guards stay spent).
        if let Ok(history) = self.log.branch()
            && !history.is_empty()
        {
            self.restore_guards(&history);
            self.restore_plan(&history);
        }
        if !below.is_empty()
            && let Some(spawner) = self.spawner()
        {
            spawner.resume(below);
        }
        let end = self.run_turn(Opening::Input(UserInput::text(assignment)), false);
        self.settle_early();
        // Background agents it started don't outlive it (its result goes
        // to the parent, and it leaves the bus, in the spawner): it ended
        // them, unless it was cut off itself and they with it.
        if self.cut_off() {
            self.stop_children();
        } else {
            self.end_children();
        }
        let last_text = self.last_assistant_text();
        let usage = self.usage.clone();
        let state = self.child.take().unwrap_or_default();
        let sections = (!state.sections.is_empty()).then(|| {
            let mut map = serde_json::Map::new();
            for (label, data) in state.sections {
                match map.get_mut(&label) {
                    Some(Json::Array(items)) => items.push(data),
                    Some(existing) => *existing = Json::Array(vec![existing.take(), data]),
                    None => {
                        map.insert(label, data);
                    },
                }
            }
            Json::Object(map)
        });
        // Stopped by the user before a terminal yield: what they said.
        let terminal = matches!(state.yielded, Some(Yielded::Error(_) | Yielded::Data(_) | Yielded::LastTurn));
        let stopped = state.stopped.filter(|_| !terminal);
        let stopped_by_user = stopped.is_some();
        let (exit_code, output, structured) = match (state.yielded, end, stopped) {
            (_, _, Some(reason)) => (1, reason, None),
            (Some(Yielded::Error(error)), _, _) => (1, error, None),
            (Some(Yielded::Data(data)), _, _) => (0, render_json(&data), Some(data)),
            (Some(Yielded::LastTurn), _, _) => (0, last_text, sections),
            (Some(Yielded::Section { .. }), _, _) | (None, TurnEnd::Done, _) => (0, last_text, sections),
            (None, TurnEnd::Aborted, _) => (1, "Aborted.".to_owned(), None),
            (None, TurnEnd::Failed(error), _) => (1, error, None),
        };
        let history = match std::mem::replace(&mut self.log, Log::Memory { entries: Vec::new() }) {
            Log::Memory { entries } => entries,
            Log::Store { .. } => Vec::new(),
        };
        ChildOutcome { exit_code, output, structured, usage, stopped_by_user, history }
    }

    /// Where its loop's messages go: [`Command`]s for it reach it there.
    pub(crate) fn inbox(&self) -> mpsc::Sender<Inbox> {
        self.tx.clone()
    }

    /// Why the calls of `message` run, in its own words: the last paragraph
    /// of the text it carries with them (none when it is only calls; an
    /// earlier reply answered something else).
    fn words_of(message: &AssistantMessage) -> Option<String> {
        crate::permissions::request::why_from(&text_of(&message.content))
    }

    fn last_assistant_text(&self) -> String {
        self.log
            .context()
            .ok()
            .and_then(|context| {
                context.messages.iter().rev().find_map(|message| match message {
                    Message::Assistant(assistant) => Some(text_of(&assistant.content)).filter(|t| !t.is_empty()),
                    _ => None,
                })
            })
            .unwrap_or_default()
    }

    fn child_done(&self) -> bool {
        self.child.as_ref().is_some_and(|child| child.yielded.is_some())
    }

    // ===== the turn =====

    fn run_turn(&mut self, opening: Opening, asked: bool) -> TurnEnd {
        self.abort = AbortSignal::default();
        self.stop_asked = false;
        // A turn that isn't Resume's: the user goes on without what dove's
        // closing cut off.
        if self.interrupted.is_some() {
            self.let_go();
        }
        self.set_status(Status::Working);
        // Guards saved since the last prompt (Settings, a suggestion) apply now.
        if self.child.is_none() && self.shared.refresh_guards(&self.cwd) {
            let problems = self.init_guards();
            self.report_guard_problems(problems);
        }
        match opening {
            Opening::Input(input) => {
                // A session's first message opens with the project's digest; an
                // agent handed an assignment gets what it needs in that.
                let first = self.child.is_none() && self.log.context().is_ok_and(|context| context.messages.is_empty());
                let digest = (first && self.shared.live_settings().file_list).then(|| crate::prompt::digest::digest(&self.cwd));
                self.open_turn();
                self.add_user_input_with(input, digest);
            },
            // The turn dove's closing cut off goes on: its start is saved,
            // and what the model reads of it ([`Self::go_on`]).
            Opening::Resumed => {},
        }
        self.look = if asked { self.first_look() } else { None };
        self.guards.new_turn();
        self.settled.new_turn();
        self.drift.new_turn();
        if let Some(briefing) = self.flock_briefing() {
            self.add_user(briefing);
        }
        let limit = self.shared.settings.max_turns.filter(|_| self.child.is_none());
        let mut turns = 0;
        // Ending with open plan items brings one reminder per turn.
        let mut reminded = false;
        // Steps that only write one file after another: one hint a turn.
        let mut write_steps = batching::WriteSteps::default();
        loop {
            if let Some(limit) = limit
                && turns >= limit
            {
                let error = format!("Stopped after {limit} turns (the max-turns limit).");
                self.notice(NoticeLevel::Error, error.clone());
                return TurnEnd::Failed(error);
            }
            // A Flock flow's budgets: the run's (paused: wait for the
            // user), this copy's own per task.
            if let Some(end) = self.flow_budget(turns) {
                return end;
            }
            if !self.wait_while_held() {
                return TurnEnd::Aborted;
            }
            turns += 1;
            self.sync_config();
            self.escalate_if_due();
            for note in std::mem::take(&mut self.mcp_notes) {
                self.add_user(note);
            }
            let message = match self.step() {
                Step::Message(message) => message,
                Step::Aborted => return TurnEnd::Aborted,
                Step::Failed(error) => return TurnEnd::Failed(error),
            };
            if let Some(auto) = &mut self.auto {
                auto.reply(&text_of(&message.content));
            }
            let calls = tool_calls(&message);
            let ran = !calls.is_empty() && matches!(message.stop_reason, StopReason::ToolUse | StopReason::Stop);
            if !ran {
                // Agents its `task` calls started early go with them.
                self.settle_early();
                // Whatever follows answers something: no streak of writes.
                write_steps.step(None, true);
            }
            // A reply sent with `plan` calls only (the final text and the
            // ticks that close the plan): once they leave no item open, the
            // turn ends on it rather than asking again for a reply it holds.
            let mut closed_with_reply = false;
            if ran {
                let ran_calls = self.resolved_calls(&calls);
                let closing = calls.iter().all(|(_, name, _)| name == plan::NAME) && !text_of(&message.content).trim().is_empty();
                let written = batching::written_files(&calls);
                let mut results = self.run_batch(calls, Self::words_of(&message));
                closed_with_reply =
                    closing && results.iter().all(|result| !result.is_error) && plan::stop_reminder(&self.plan).is_none();
                let ran_at = Instant::now();
                // Work that looks done: name the dev servers it left running.
                let settled = self.settled.observe(&self.cwd, &ran_calls, &mut results);
                if let Some(at) = settled
                    && let Some(note) = self.shared.services.running_note()
                {
                    let text = format!("\n<system-reminder reason=\"services\">{note}</system-reminder>");
                    results[at].content.push(Content::Text { text, text_signature: None });
                }
                // Steps drifting from the deliverable: one reminder rides on the step.
                self.drift.observe(&self.cwd, &self.run_ctx.scratch, &ran_calls, &mut results, settled.is_some());
                waiting::note(&ran_calls, &mut results);
                // A tool that stopped answering, or an agent that looks stuck, waits for you.
                let stalled = self.stalls(&ran_calls, &mut results);
                if let Some(auto) = &mut self.auto {
                    auto.ran(&ran_calls, &results);
                }
                if write_steps.step(written, results.iter().all(|result| !result.is_error))
                    && let Some(last) = results.last_mut()
                {
                    last.content.push(Content::Text { text: batching::HINT.into(), text_signature: None });
                }
                if results.iter().any(|result| !result.is_error && result.tool_name == "task") {
                    self.lead_the_flock();
                }
                // Guards that watch what it did: nudges ride on the results.
                let after = self.guard_after(Some(&mut results));
                log::debug!("tool results checked (settled checks, guards) in {} ms", ran_at.elapsed().as_millis());
                for result in results {
                    self.persist(EntryBody::Message { message: Message::ToolResult(result) });
                }
                for image in std::mem::take(&mut self.shown) {
                    let data = shown_image_json(&image);
                    self.persist(EntryBody::Custom { custom_type: SHOWN_IMAGE_ENTRY.into(), data });
                }
                for (call, card) in std::mem::take(&mut self.cards) {
                    if let Ok(card) = serde_json::to_value(&card) {
                        let data = serde_json::json!({ "call": call, "card": card });
                        self.persist(EntryBody::Custom { custom_type: TOOL_CARD_ENTRY.into(), data });
                    }
                }
                if let Some(correction) = after.correction {
                    self.add_correction(correction);
                    closed_with_reply = false;
                }
                if self.abort.is_aborted() || after.stop || stalled {
                    return TurnEnd::Aborted;
                }
            } else if !calls.is_empty() {
                // Any other stop with calls: their arguments may be cut off.
                let limit = self.model.as_ref().map(|model| model.max_tokens);
                self.placeholders(&calls, Unran::Cut(limit));
            }
            if self.child_done() {
                return TurnEnd::Done;
            }
            if !ran {
                // A reply that tripped a guard: its correction follows it,
                // and the turn goes on for the agent to act on it.
                let after = self.guard_after(None);
                if after.stop {
                    return TurnEnd::Aborted;
                }
                if let Some(correction) = after.correction
                    && !self.closed
                    && !self.abort.is_aborted()
                {
                    self.add_correction(correction);
                    continue;
                }
            }
            if self.closed || self.abort.is_aborted() {
                return TurnEnd::Aborted;
            }
            if let Some(input) = self.steering.pop_front() {
                self.add_user_input(input);
                continue;
            }
            // Mail from other agents, as a digest at the step boundary
            // (it keeps a turn that would end going).
            if let Some(briefing) = self.flock_briefing() {
                self.add_user(briefing);
                continue;
            }
            if ran && !closed_with_reply {
                continue;
            }
            if !reminded && let Some(reminder) = plan::stop_reminder(&self.plan) {
                reminded = true;
                self.persist(EntryBody::CustomMessage { custom_type: PLAN_REMINDER.into(), content: reminder });
                continue;
            }
            if let Some(child) = &mut self.child
                && child.reminders < MAX_YIELD_REMINDERS
            {
                child.reminders += 1;
                let reminder = yield_reminder(child.reminders, MAX_YIELD_REMINDERS);
                self.add_user(reminder);
                continue;
            }
            return TurnEnd::Done;
        }
    }

    /// Hold the next request's expected cost against its Flock flow run's
    /// budget, waiting while the run is paused or until requests in flight
    /// leave room: its prompt at the model's input price plus its output,
    /// estimated as this agent's average so far (else up to 4,096 tokens).
    /// `None`: no run, nothing to hold.
    fn reserve_spend(&mut self, model: &Model, context: &Context) -> Result<Option<crate::flow::budget::Reservation>, Box<Step>> {
        let Some(run) = self.flow_run.clone() else { return Ok(None) };
        let replies = self.requests.max(1);
        let output = if self.usage.output > 0 { self.usage.output / replies } else { u64::from(model.max_tokens).min(4096) };
        let estimate = (request_tokens(context) as f64 * model.pricing.input + output as f64 * model.pricing.output) / 1e6;
        let mut paused = false;
        loop {
            match run.budget().try_reserve(estimate) {
                crate::flow::budget::Admit::Go(reservation) => {
                    if paused {
                        self.set_status(Status::Working);
                    }
                    return Ok(Some(reservation));
                },
                crate::flow::budget::Admit::Stop(error) => return Err(Box::new(self.fail(error))),
                // The user stopped the run: cut off, as a Stop cuts a turn.
                crate::flow::budget::Admit::Aborted => return Err(Box::new(Step::Aborted)),
                crate::flow::budget::Admit::Wait => {
                    if !paused && run.budget().paused() {
                        paused = true;
                        self.set_status(Status::NeedsYou);
                    }
                    if !self.backoff(Duration::from_millis(50)) {
                        return Err(Box::new(Step::Aborted));
                    }
                },
            }
        }
    }

    /// Before a request of an agent in a Flock flow run: wait while the
    /// run's budget is paused (the user answers its question, or sets a new
    /// budget; stopping the run stops this agent), remind it once per 80 %
    /// warning, and when this copy has spent its budget per task ask the
    /// user whether it goes on. `Some`: how its turn ends instead. `steps`:
    /// the requests it made so far.
    fn flow_budget(&mut self, steps: u32) -> Option<TurnEnd> {
        let run = self.flow_run.clone()?;
        let budget = run.budget();
        if budget.paused() && !budget.stopped() {
            self.set_status(Status::NeedsYou);
            while budget.paused() && !budget.stopped() {
                if !self.backoff(Duration::from_millis(100)) {
                    return Some(TurnEnd::Aborted);
                }
            }
            self.set_status(Status::Working);
        }
        if let Err(error) = budget.wait(&self.abort) {
            // Stopped by the user's Stop: cut off, not failed on a budget.
            if budget.stopped_by_you() {
                return Some(TurnEnd::Aborted);
            }
            self.notice(NoticeLevel::Warning, error.clone());
            return Some(if self.abort.is_aborted() { TurnEnd::Aborted } else { TurnEnd::Failed(error) });
        }
        let (warnings, reminder) = budget.warning();
        if warnings > self.budget_warnings {
            self.budget_warnings = warnings;
            if let Some(reminder) = reminder {
                self.add_user(reminder);
            }
        }
        // A copy's own budget per task (the user may have raised it for
        // every copy of its node meanwhile).
        let (Some(own), Some(node)) = (self.task_budget, self.node.clone()) else { return None };
        self.child.as_ref()?;
        let limit = budget.task_limit(&node, own);
        if self.usage.cost.total < limit {
            return None;
        }
        let name = self.agent_name.clone().unwrap_or_else(|| "This agent".into());
        let role = run.compiled.agent(&node).map_or_else(|| name.to_string(), |agent| agent.role.clone());
        let abort = self.external_abort.clone().unwrap_or_else(|| self.abort.clone());
        self.set_status(Status::NeedsYou);
        let answer = budget.ask_task(&node, &name, &role, limit, &abort);
        self.set_status(Status::Working);
        match answer {
            TaskBudget::Continue(more) => {
                self.task_budget = Some(more);
                None
            },
            TaskBudget::Stop => {
                let did = self.last_assistant_text();
                let did = if did.trim().is_empty() { "nothing it reported yet.".to_owned() } else { did };
                Some(TurnEnd::Failed(format!(
                    "Stopped at its budget per task ({}) after {steps} steps. What it did: {did}",
                    usd(limit)
                )))
            },
        }
    }

    /// One assistant message: compaction when due, the request, retries,
    /// overflow compaction, credential refresh.
    fn step(&mut self) -> Step {
        let (mut attempt, mut overflowed, mut reauthed, mut loops, mut resumed) = (0, false, false, 0, 0);
        loop {
            if self.abort.is_aborted() {
                return Step::Aborted;
            }
            let prep = Instant::now();
            self.ensure_tools();
            let tools_ms = prep.elapsed().as_millis();
            let Some(model) = self.model.clone() else {
                return self.fail("No model is selected.".into());
            };
            let context = match self.log.context() {
                Ok(context) => context,
                Err(error) => return self.fail(format!("Can't rebuild the session: {error:#}")),
            };
            let mark = Instant::now();
            let settings = self.shared.live_settings().compaction;
            let tokens = self.context_tokens(&context.messages);
            let due = needs_compaction(tokens, &model, &settings)
                || pays_to_compact(tokens, self.carried, condensed_tokens(self.fixed_tokens(), &settings), &model, &settings);
            if due || self.compact_requested {
                let manual = std::mem::take(&mut self.compact_requested);
                if let Compacted::Aborted = self.compact(&model, manual, true) {
                    return Step::Aborted;
                }
            }
            let compaction_ms = mark.elapsed().as_millis();
            let mark = Instant::now();
            let auth = match self.auth(&model) {
                Ok(auth) => auth,
                Err(error) => match self.pause(&model, ErrorClass::Auth, &error, None, true) {
                    Some(pausing::Paused::Again) => continue,
                    _ => return self.fail(error),
                },
            };
            let messages = match self.log.context() {
                Ok(context) => context.messages,
                Err(error) => return self.fail(format!("Can't rebuild the session: {error:#}")),
            };
            let context = Context {
                system: self.system.clone(),
                messages,
                tools: self.tools.iter().map(|tool| tool.spec()).collect(),
            };
            // Another agent was told to come back later: this one would be too.
            if let Some(wait) = self.shared.held_for(&model, &auth) {
                // Spread out the restart of everyone who waited.
                let wait = wait + Duration::from_millis((uuid::Uuid::now_v7().as_u128() % 3000) as u64);
                self.notice(
                    NoticeLevel::Warning,
                    format!("The provider is limiting this account's requests. Waiting {} before the next one.", format_duration(wait)),
                );
                if !self.backoff(wait) {
                    return Step::Aborted;
                }
            }
            // In a Flock flow run with a budget, the request's expected cost
            // is held against it until its real cost is charged.
            let _reserved = match self.reserve_spend(&model, &context) {
                Ok(reserved) => reserved,
                Err(step) => return *step,
            };
            log::debug!(
                "request {} prepared in {} ms: tools and prompt {tools_ms} ms, compaction check {compaction_ms} ms, auth, context and budget {} ms",
                self.requests + 1,
                prep.elapsed().as_millis(),
                mark.elapsed().as_millis()
            );
            // What the prompt costs if the reply ends before the provider counts it.
            let prompt = request_tokens(&context);
            // The first look is taken unseen: only what stands is shown.
            let look = self.look.map(|(_, effort)| effort);
            let sent = Instant::now();
            let streamed = match look {
                Some(effort) => {
                    let options =
                        StreamOptions { effort: Some(effort), max_tokens: Some(LOOK_MAX_TOKENS), ..self.request_options(None) };
                    self.stream_with(&model, context, auth.clone(), options, false)
                },
                None => self.stream(&model, context, auth.clone()),
            };
            let mut message = match streamed {
                // So is one dove's closing cut off: the turn stays open.
                Streamed::Aborted(mut message) if look.is_some() || self.cut_off() => {
                    self.estimate_unreported(&model, prompt, &mut message);
                    self.account_aside(&model, &mut message);
                    return Step::Aborted;
                },
                Streamed::Aborted(mut message) => {
                    self.estimate_unreported(&model, prompt, &mut message);
                    self.finish_aborted(&model, message);
                    return Step::Aborted;
                },
                Streamed::Done(mut message) => {
                    self.estimate_unreported(&model, prompt, &mut message);
                    message
                },
                // A guard cut it: dropped (its cost counted), the correction
                // added, requested again.
                Streamed::Guarded(mut message, items) => {
                    self.estimate_unreported(&model, prompt, &mut message);
                    let guarded = self.guard_response(&model, &mut message, true, items);
                    self.settle_early();
                    match guarded {
                        Guarded::Retry => continue,
                        // A cut stream can't go on: what it cost counts, and
                        // the step is asked again (or the turn stops).
                        Guarded::Go | Guarded::Stop => {
                            self.account_aside(&model, &mut message);
                            self.fail_streamed_tools("Stopped by a guard before it ran.");
                            if matches!(guarded, Guarded::Stop) {
                                return Step::Aborted;
                            }
                            continue;
                        },
                    }
                },
            };
            if look.is_some() && message.stop_reason != StopReason::Error {
                if !self.look_stands(&message) {
                    // Not a split: decided again, at the session's effort.
                    self.flock_effort = None;
                    self.account_aside(&model, &mut message);
                    self.settle_early();
                    continue;
                }
                self.reconcile(&BTreeMap::new(), &message);
            }
            if message.stop_reason != StopReason::Error {
                // Arguments that came as broken JSON, repaired where that fits
                // (not a reply cut short: its calls don't run).
                let runs = matches!(message.stop_reason, StopReason::ToolUse | StopReason::Stop);
                let repaired = if runs { self.repair_calls(&mut message) } else { Vec::new() };
                // Guards decide before anything of it runs or is kept.
                match self.guard_response(&model, &mut message, false, Vec::new()) {
                    Guarded::Go => {},
                    Guarded::Retry => {
                        self.settle_early();
                        continue;
                    },
                    Guarded::Stop => {
                        self.account(&model, &mut message);
                        let calls = tool_calls(&message);
                        self.persist(EntryBody::Message { message: Message::Assistant(message) });
                        self.placeholders(&calls, Unran::Guard);
                        self.settle_early();
                        return Step::Aborted;
                    },
                }
                self.account(&model, &mut message);
                self.persist(EntryBody::Message { message: Message::Assistant(message.clone()) });
                for data in repaired {
                    self.persist(EntryBody::Custom { custom_type: ARGS_REPAIRED_ENTRY.into(), data });
                }
                self.guard_spent(&message);
                return Step::Message(message);
            }
            // A failed response's calls never run, whether it is retried or not.
            self.settle_early();
            let error = message.error_message.clone().unwrap_or_else(|| "The provider failed without a message.".into());
            // Kept where it can be found later: what the request ran into
            // (a timeout, a status, no connection), not only the board's word.
            log::warn!(
                "{}/{}: request failed ({}) after {:.1} s and {} output tokens: {error}",
                model.provider,
                model.id,
                dove_llm::failure_kind(&error),
                sent.elapsed().as_secs_f64(),
                message.usage.output,
            );
            // A reply cut short as a loop is sampled again, but not forever:
            // a model that keeps looping ends the turn.
            let looped = dove_llm::is_loop_error(&error);
            match classify_error(None, &error) {
                ErrorClass::Retryable if looped && loops >= MAX_LOOP_RESAMPLES => {},
                ErrorClass::Retryable if attempt < self.shared.hooks.max_retries => {
                    // The attempt is paid for even though it is sampled again.
                    self.account_aside(&model, &mut message);
                    loops += u32::from(looped);
                    attempt += 1;
                    self.fail_streamed_tools(&error);
                    let mut delay = (self.shared.hooks.retry_delay)(attempt);
                    // The provider said when to come back. Wait that long,
                    // five minutes at most before looking again (limits
                    // often lift early), and keep the session's other
                    // agents from running into the same wall.
                    if let Some(asked) = retry_after_hint(&error) {
                        delay = delay.max(asked.min(Duration::from_millis(MAX_DELAY_MS)));
                        self.shared.hold_requests(&model, &auth, delay);
                    }
                    let max = self.shared.hooks.max_retries;
                    self.notice(
                        NoticeLevel::Warning,
                        format!("{error}. Retrying in {} (attempt {attempt} of {max}).", format_duration(delay)),
                    );
                    if !self.wait_out(&model, &error, delay, attempt, max) {
                        return Step::Aborted;
                    }
                    continue;
                },
                ErrorClass::Overflow if !overflowed => {
                    overflowed = true;
                    self.account_aside(&model, &mut message);
                    self.fail_streamed_tools(&error);
                    match self.compact(&model, false, false) {
                        Compacted::Done => continue,
                        Compacted::Aborted => return Step::Aborted,
                        Compacted::Nothing | Compacted::Failed => {},
                    }
                },
                ErrorClass::Auth if !reauthed && auth.credential_id.is_some() => {
                    reauthed = true;
                    self.account_aside(&model, &mut message);
                    self.fail_streamed_tools(&error);
                    if let Some(credential) = auth.credential_id {
                        self.shared.creds.report_failure(credential, ErrorClass::Auth);
                    }
                    continue;
                },
                _ => {},
            }
            // A trouble that can be waited out (a key, an outage) pauses the
            // agent with its work kept and asks how to go on. A model that
            // keeps looping is not one: its turn ends.
            let paused = if looped {
                None
            } else {
                self.pause(&model, classify_error(None, &error), &error, auth.credential_id, resumed < pausing::MAX_AUTO_RESUMES)
            };
            if let Some(pausing::Paused::Again | pausing::Paused::Back) = paused {
                self.account_aside(&model, &mut message);
                self.fail_streamed_tools(&error);
                // Sent again by itself, the request goes once (a failure
                // pauses again), and only so often; sent by you, it is
                // retried as a new one.
                if let Some(pausing::Paused::Back) = paused {
                    resumed += 1;
                } else {
                    resumed = 0;
                    attempt = 0;
                }
                continue;
            }
            let sent_back = match paused {
                Some(pausing::Paused::SentBack(why)) => Some(why),
                _ => None,
            };
            // A provider failure ends the turn with the error message saved.
            self.account(&model, &mut message);
            let calls = tool_calls(&message);
            self.persist(EntryBody::Message { message: Message::Assistant(message) });
            self.placeholders(&calls, Unran::Failed(&error));
            if let Some(why) = sent_back {
                return Step::Failed(why);
            }
            return self.fail(error);
        }
    }

    fn fail(&mut self, error: String) -> Step {
        self.notice(NoticeLevel::Error, error.clone());
        Step::Failed(error)
    }

    /// The first look at a job the user just gave, if one is taken. A lead
    /// thinks about a new job as hard as its session is set to, and at a
    /// high effort that is minutes before the first agent starts and most
    /// of an hour of review after the last one finished (measured on three
    /// small fixes: 32 to 52 minutes at `max`, 8 at `medium`, for the same
    /// result). So a lead that thinks harder than `flockThinking` takes its
    /// first steps at that effort: it looks around (reads, searches, runs
    /// commands), and when the work splits it hands it out and stays at
    /// that effort for the job ([`Self::lead_the_flock`]). What else it
    /// would do is dropped unseen and decided again at the session's
    /// effort ([`Self::look_stands`]), as is everything it then does alone.
    ///
    /// A request at another effort makes the provider write the
    /// conversation into its cache again, so a lead at its session's effort
    /// takes the look only while the conversation is short; one that last
    /// led a flock is at the look's effort already. While agents are at
    /// work there is nothing to decide: the job goes on as it is.
    fn first_look(&mut self) -> Option<(u32, Effort)> {
        let effort = self.flock_level()?;
        self.ensure_tools();
        self.find_tool("task")?;
        if self.flock.as_ref().is_some_and(|flock| flock.running_descendants() > 0) {
            return None;
        }
        if self.flock_effort.is_none() {
            let conversation: u64 = self.log.context().ok()?.messages.iter().map(estimate_tokens).sum();
            if conversation > LOOK_MAX_CONVERSATION {
                return None;
            }
        }
        Some((LOOK_STEPS, effort))
    }

    /// `flockThinking` for this agent's model, when it is a lead (the
    /// session's own agent, or a Flock flow's Team lead) whose session
    /// thinks harder than that.
    fn flock_level(&self) -> Option<Effort> {
        if self.child.is_some() && !self.leads {
            return None;
        }
        let model = self.model.as_ref()?;
        // Where the effort opens the prompt (DeepSeek), a request at another
        // effort reads none of the conversation from the cache: the whole
        // prompt is paid again at the uncached price, each way, which costs
        // more than the reasoning the lower effort saves. Such a lead keeps
        // its session's effort.
        if dove_llm::effort_opens_prompt(model) {
            return None;
        }
        // Auto changes the effort once, when the task proves hard; another
        // change would make the provider write the conversation again too.
        if self.auto.is_some() {
            return None;
        }
        let wanted = self.shared.live_settings().flock_thinking?;
        let effort = clamp_effort(model, Some(wanted))?;
        self.effort.is_some_and(|own| own > effort).then_some(effort)
    }

    /// Work was handed out: from here the agents do the thinking, and the
    /// lead coordinates and checks at `flockThinking` until it works alone
    /// again. A lead still at its session's effort changes over only while
    /// that costs less than it saves ([`FLOCK_MAX_CONVERSATION`]).
    fn lead_the_flock(&mut self) {
        let Some(effort) = self.flock_level() else { return };
        if self.flock_effort.is_some() {
            return;
        }
        let conversation = |agent: &Self| -> u64 {
            agent.log.context().map_or(u64::MAX, |context| context.messages.iter().map(estimate_tokens).sum())
        };
        if self.sent_with == Some(effort) || conversation(self) <= FLOCK_MAX_CONVERSATION {
            self.flock_effort = Some(effort);
        }
    }

    /// The effort the conversation's requests go out with: the session's,
    /// or `flockThinking` while this lead runs a flock.
    fn thinking(&self) -> Option<Effort> {
        self.flock_effort.or(self.effort)
    }

    /// Whether a reply of the first look stands: every call in it looks
    /// around or leads the flock, by the tools' own tiers (anything but a
    /// write, and no command with a critical pattern). An answer, a change
    /// to a file or a reply cut short is for the session's own effort to
    /// decide. The look ends when it has handed work out, doesn't stand or
    /// runs out of steps; without a hand-out the lead is on its own, at its
    /// session's effort.
    fn look_stands(&mut self, message: &AssistantMessage) -> bool {
        let Some((left, effort)) = self.look.take() else { return true };
        let calls = tool_calls(message);
        let looks = |(_, name, args): &(String, String, Json)| {
            self.callable(name).is_some_and(|tool| {
                let tier = tool.tier_in(args, &self.cwd);
                tier.tier != Tier::Write && tier.override_reason.is_none()
            })
        };
        let whole = matches!(message.stop_reason, StopReason::ToolUse | StopReason::Stop);
        if !whole || calls.is_empty() || !calls.iter().all(looks) {
            let names: Vec<&str> = calls.iter().map(|(_, name, _)| name.as_str()).collect();
            log::info!("first look: a reply ({:?}, calls {names:?}) is decided again at the session's effort", message.stop_reason);
            return false;
        }
        if !calls.iter().any(|(_, name, _)| name == "task") && left > 1 {
            self.look = Some((left - 1, effort));
        } else {
            // The look is over. A hand-out that works sets this again
            // ([`Self::lead_the_flock`]); without one the lead is on its own.
            self.flock_effort = None;
        }
        true
    }

    /// Stream one request into items. Returns at `Done`, or at once when
    /// the turn is aborted (the stream thread is detached).
    fn stream(&mut self, model: &Model, context: Context, auth: ResolvedAuth) -> Streamed {
        let options = self.request_options(None);
        self.stream_with(model, context, auth, options, true)
    }

    /// [`Self::stream`] with `options`; not `shown`, nothing of the reply
    /// reaches the transcript (the caller shows it, or drops it). Either
    /// way the agents of its `task` calls start as their items arrive
    /// ([`Self::start_early`]).
    fn stream_with(&mut self, model: &Model, context: Context, auth: ResolvedAuth, mut options: StreamOptions, shown: bool) -> Streamed {
        self.requests += 1;
        let request = self.requests;
        self.sent_with = options.effort;
        // Agents started together send the same prefix: one loads it into
        // the provider's cache, the others wait for that and then read it.
        let gate = Instant::now();
        let mut pass = (options.cache != CacheRetention::None && model.pricing.cache_read < model.pricing.input)
            .then(|| self.shared.warm.enter(head_key(model, &context), &self.abort));
        log::debug!("request {request}: prompt-cache gate passed in {} ms", gate.elapsed().as_millis());
        let context = Arc::new(context);
        // While this turn waits (a long answer, a long command, agents at
        // work), the prompt just sent is kept alive in the provider's cache,
        // unless that cache outlives the wait anyway.
        self.kept_warm = (pass.is_some() && !dove_llm::prompt_cache_outlives_pauses(model)).then(|| KeptWarm {
            model: model.clone(),
            context: context.clone(),
            options: options.clone(),
            auth: auth.clone(),
            touched: Instant::now(),
            refreshes: 0,
            idle: false,
        });
        // Guards that read the stream; with one, the request gets its own
        // abort, so a guard can cut it without stopping the turn.
        self.scan = self.guards.scan(&model_id(model));
        let request_abort = if self.scan.is_some() { AbortSignal::default() } else { self.abort.clone() };
        options.abort = request_abort.clone();
        spawn_stream(self.shared.providers.clone(), model.clone(), context, options, auth, self.tx.clone(), request);
        self.tool_items.clear();
        let mut blocks: BTreeMap<usize, Block> = BTreeMap::new();
        // The `task` calls followed as they stream: id, arguments so far,
        // items looked at.
        let mut launching: BTreeMap<usize, (String, TaskStream, usize)> = BTreeMap::new();
        loop {
            if self.abort.is_aborted() {
                request_abort.abort();
                let message = self.partial(model, &blocks);
                return Streamed::Aborted(message);
            }
            let Some(message) = self.next(None) else { continue };
            // Any event of this request but a failure means its response has begun.
            if let (Some(pass), Inbox::Stream(id, event)) = (&mut pass, &message)
                && *id == request
                && !matches!(event, StreamEvent::Done(done) if matches!(done.stop_reason, StopReason::Error | StopReason::Aborted))
            {
                pass.started();
            }
            match message {
                Inbox::Stream(id, StreamEvent::Done(mut message)) if id == request => {
                    // DeepSeek tool-call markup the stream couldn't heal is not
                    // kept: replayed, it teaches the model to write calls as text.
                    let target = dove_llm::is_dsml_leak_target(model);
                    let tool = if target { crate::guards::behaviour::dsml_tool(&text_of(&message.content)) } else { None };
                    let leaked = target && dove_llm::remove_dsml_leak(&mut message);
                    let made_no_call = message.stop_reason == StopReason::Stop
                        && !message.content.iter().any(|block| matches!(block, Content::ToolCall { .. }));
                    self.dsml_leaked = (leaked && made_no_call).then_some(tool);
                    // Agents started for a call follow its id if it is made unique.
                    let streamed = self.early.is_some().then(|| call_ids(&message));
                    self.unique_ids(&mut message);
                    if let (Some(spawner), Some(streamed)) = (&self.early, streamed) {
                        for (from, to) in streamed.iter().zip(call_ids(&message)) {
                            if *from != to {
                                spawner.rename_call(from, &to);
                            }
                        }
                    }
                    if shown {
                        self.reconcile(&blocks, &message);
                    }
                    return if message.stop_reason == StopReason::Aborted {
                        Streamed::Aborted(message)
                    } else {
                        Streamed::Done(message)
                    };
                },
                Inbox::Stream(id, event) if id == request => match event {
                    StreamEvent::TextDelta { index, delta } => {
                        let cut = self.guard_text(index, &delta, false);
                        if shown {
                            self.on_delta(&mut blocks, index, delta, false);
                        }
                        if cut {
                            return self.cut_stream(model, &blocks, &request_abort);
                        }
                    },
                    StreamEvent::ThinkingDelta { index, delta } => {
                        let cut = self.guard_text(index, &delta, true);
                        if shown {
                            self.on_delta(&mut blocks, index, delta, true);
                        }
                        if cut {
                            return self.cut_stream(model, &blocks, &request_abort);
                        }
                    },
                    StreamEvent::ToolCallStart { index, id, name } => {
                        self.guard_tool_start(index, &name);
                        if name == "task" && self.may_start_early() {
                            launching.insert(index, (id.clone(), TaskStream::default(), 0));
                        }
                        if shown {
                            let item = self.item_id("tool");
                            let mut call = self.tool_item(&name, &Json::Null);
                            call.id = item.clone();
                            let paths = (call.kind == ToolKind::Edit).then(PathScan::default);
                            let live = (name == edit::NAME).then(LiveEdit::default);
                            (self.emit)(Event::ItemAdded(Item::Tool(call)));
                            blocks.insert(index, Block::Tool { item, id, name, json: String::new(), paths, live });
                        }
                    },
                    StreamEvent::ToolCallDelta { index, partial_json } => {
                        if let Some((call, stream, looked)) = launching.get_mut(&index) {
                            stream.push(&partial_json);
                            self.start_early(call, stream, looked);
                        }
                        let (mut named, mut changing) = (None, None);
                        if let Some(Block::Tool { item, name, json, paths, live, .. }) = blocks.get_mut(&index) {
                            json.push_str(&partial_json);
                            // The file it writes shows once its path has
                            // streamed ("Writing main.cpp"), not once all
                            // its content has.
                            if let Some(path) = paths.as_mut().and_then(|paths| paths.scan(json)) {
                                named = Some((item.clone(), name.clone(), path));
                            }
                            // An edit's change shows as it streams, line by line.
                            if let Some(args) = live.as_mut().and_then(|live| live.args(json, &partial_json)) {
                                changing = Some((item.clone(), name.clone(), args));
                            }
                        }
                        if let Some((item, name, args)) = changing {
                            let mut call = self.tool_item(&name, &args);
                            call.id = item;
                            call.card = edit::card_from_args(&args);
                            (self.emit)(Event::ItemUpdated(Item::Tool(call)));
                        } else if let Some((item, name, path)) = named {
                            let mut call = self.tool_item(&name, &serde_json::json!({ "path": path }));
                            call.id = item;
                            (self.emit)(Event::ItemUpdated(Item::Tool(call)));
                        }
                        if self.guard_tool_delta(index, &partial_json) {
                            return self.cut_stream(model, &blocks, &request_abort);
                        }
                    },
                    _ => {},
                },
                Inbox::Stream(..) => {},
                other => self.background(other),
            }
        }
    }

    /// Whether the agents of a `task` call may start while it streams: it
    /// would run without asking, and this agent can start agents. Makes
    /// the spawner they start with, which the calls then run with.
    fn may_start_early(&mut self) -> bool {
        if self.early.is_none() {
            let Some(tool) = self.find_tool("task") else { return false };
            if !matches!(self.policy.decide("task", &tool.tier(&Json::Null)), Decision::Allow) {
                return false;
            }
            self.early = self.spawner();
        }
        self.early.is_some()
    }

    /// Start the agents of the `task` call `call` whose items have closed
    /// since the `looked` first, once its `context` is whole too: those
    /// that run in the background and aren't a `resume`.
    fn start_early(&self, call: &str, stream: &TaskStream, looked: &mut usize) {
        let (Some(spawner), Some(context)) = (&self.early, &stream.context) else { return };
        while *looked < stream.items.len() {
            let index = *looked;
            *looked += 1;
            if let Some(spec) = early_item(index, &stream.items[index], stream.blocking) {
                spawner.start_early(call, context, index, spec);
            }
        }
    }

    /// Drop the agents started while this response's `task` calls streamed
    /// that no call adopted (it never ran, or its item changed); what they
    /// used stays in the totals.
    fn settle_early(&mut self) {
        let Some(spawner) = self.early.take() else { return };
        let used = spawner.settle();
        for usage in &used {
            self.usage_add(usage);
        }
        if !used.is_empty() {
            self.emit_usage(None);
        }
    }

    fn on_delta(&mut self, blocks: &mut BTreeMap<usize, Block>, index: usize, delta: String, thinking: bool) {
        match blocks.get_mut(&index) {
            Some(Block::Text { item, text } | Block::Thinking { item, text }) => {
                text.push_str(&delta);
                (self.emit)(Event::TextDelta { id: item.clone(), delta });
            },
            Some(Block::Tool { .. }) => {},
            None => {
                let item = self.item_id(if thinking { "t" } else { "a" });
                let added = if thinking {
                    Item::Thinking { id: item.clone(), text: delta.clone() }
                } else {
                    Item::Assistant { id: item.clone(), text: delta.clone() }
                };
                (self.emit)(Event::ItemAdded(added));
                let block = if thinking { Block::Thinking { item, text: delta } } else { Block::Text { item, text: delta } };
                blocks.insert(index, block);
            },
        }
    }

    /// Bring the streamed items in line with the final message, and keep
    /// its tool items for the batch.
    fn reconcile(&mut self, blocks: &BTreeMap<usize, Block>, message: &AssistantMessage) {
        for (index, content) in message.content.iter().enumerate() {
            match (content, blocks.get(&index)) {
                (Content::Text { text, .. }, Some(Block::Text { item, text: shown })) => {
                    if text != shown {
                        (self.emit)(Event::ItemUpdated(Item::Assistant { id: item.clone(), text: text.clone() }));
                    }
                },
                (Content::Thinking { thinking, .. }, Some(Block::Thinking { item, text: shown })) => {
                    if thinking != shown {
                        (self.emit)(Event::ItemUpdated(Item::Thinking { id: item.clone(), text: thinking.clone() }));
                    }
                },
                (Content::Text { text, .. }, _) if !text.is_empty() => {
                    let id = self.item_id("a");
                    (self.emit)(Event::ItemAdded(Item::Assistant { id, text: text.clone() }));
                },
                (Content::Thinking { thinking, .. }, _) if !thinking.is_empty() => {
                    let id = self.item_id("t");
                    (self.emit)(Event::ItemAdded(Item::Thinking { id, text: thinking.clone() }));
                },
                (Content::ToolCall { id, name, arguments, .. }, _) => {
                    let streamed = blocks.values().find_map(|block| match block {
                        Block::Tool { item, id: streamed, .. } if streamed == id => Some(item.clone()),
                        _ => None,
                    });
                    let streamed = streamed.or_else(|| match blocks.get(&index) {
                        Some(Block::Tool { item, .. }) => Some(item.clone()),
                        _ => None,
                    });
                    let mut call = self.tool_item(name, arguments);
                    match streamed {
                        Some(item) => {
                            call.id = item;
                            (self.emit)(Event::ItemUpdated(Item::Tool(call.clone())));
                        },
                        None => (self.emit)(Event::ItemAdded(Item::Tool(call.clone()))),
                    }
                    self.tool_items.insert(id.clone(), call);
                },
                _ => {},
            }
        }
    }

    /// The aborted message from what streamed so far.
    fn partial(&mut self, model: &Model, blocks: &BTreeMap<usize, Block>) -> AssistantMessage {
        let content = blocks
            .values()
            .map(|block| match block {
                Block::Text { text, .. } => Content::Text { text: text.clone(), text_signature: None },
                Block::Thinking { text, .. } => Content::Thinking { thinking: text.clone(), thinking_signature: None },
                Block::Tool { id, name, json, .. } => Content::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: serde_json::from_str(json).unwrap_or_else(|_| Json::Object(Default::default())),
                    thought_signature: None,
                },
            })
            .collect();
        let mut message = failed_message(model, StopReason::Aborted, ABORTED);
        message.content = content;
        self.unique_ids(&mut message);
        self.reconcile(blocks, &message);
        message
    }

    /// A reply that ended before the provider counted it (cut short by the
    /// loop guard, stopped, or a stream that broke) is still paid for: its
    /// prompt is estimated from the request (`prompt` tokens; what the request
    /// before it sent at the same effort counted as read from the cache), its
    /// output from what streamed (the provider's estimate, else the partial
    /// message's text). Marked `estimated` and priced again. A reply that
    /// streamed nothing (refused before it began) costs nothing.
    fn estimate_unreported(&self, model: &Model, prompt: u64, message: &mut AssistantMessage) {
        let usage = &mut message.usage;
        if usage.input + usage.cache_read + usage.cache_write > 0 {
            return;
        }
        if usage.output == 0 {
            let chars: usize = message
                .content
                .iter()
                .map(|block| match block {
                    Content::Text { text, .. } => text.chars().count(),
                    Content::Thinking { thinking, .. } => thinking.chars().count(),
                    Content::ToolCall { arguments, .. } => arguments.to_string().chars().count(),
                    _ => 0,
                })
                .sum();
            usage.output = chars.div_ceil(4) as u64;
        }
        if usage.output == 0 {
            return;
        }
        let held = match &self.cached {
            Some((id, effort, held)) if *id == model_id(model) && *effort == self.sent_with => *held,
            _ => 0,
        };
        usage.cache_read = held.min(prompt);
        usage.input = prompt - usage.cache_read;
        usage.estimated = true;
        usage.cost = Default::default();
        price(model, usage);
    }

    fn finish_aborted(&mut self, model: &Model, mut message: AssistantMessage) {
        message.error_message.get_or_insert_with(|| ABORTED.to_owned());
        self.account(model, &mut message);
        let calls = tool_calls(&message);
        self.persist(EntryBody::Message { message: Message::Assistant(message) });
        self.placeholders(&calls, Unran::Stopped { running: false });
    }

    /// Failed results for calls that never ran, saved and shown.
    fn placeholders(&mut self, calls: &[(String, String, Json)], why: Unran) {
        for (id, name, args) in calls {
            let text = unran_text(why);
            let mut item = self.tool_items.remove(id).unwrap_or_else(|| self.tool_item(name, args));
            item.status = ToolStatus::Failed;
            item.output = text.clone();
            (self.emit)(Event::ItemUpdated(Item::Tool(item)));
            let result = ToolResultMessage {
                tool_call_id: id.clone(),
                tool_name: name.clone(),
                content: vec![Content::Text { text, text_signature: None }],
                is_error: true,
                timestamp: now_ms(),
            };
            self.persist(EntryBody::Message { message: Message::ToolResult(result) });
        }
    }

    /// The tool items of a request that is retried or failed.
    fn fail_streamed_tools(&mut self, error: &str) {
        for (_, mut item) in self.tool_items.drain() {
            item.status = ToolStatus::Failed;
            item.output = error.to_owned();
            (self.emit)(Event::ItemUpdated(Item::Tool(item)));
        }
    }

    /// Wait out a retry delay; false when aborted meanwhile.
    fn backoff(&mut self, delay: Duration) -> bool {
        let deadline = Instant::now() + delay;
        self.retry_now = false;
        while Instant::now() < deadline {
            if self.abort.is_aborted() {
                return false;
            }
            if let Some(message) = self.next(Some(deadline)) {
                self.background(message);
            }
            if std::mem::take(&mut self.retry_now) {
                break;
            }
        }
        !self.abort.is_aborted()
    }

    // ===== compaction =====

    /// Condense the head of the branch into notes and save a compaction
    /// entry, reporting `Event::Compaction`. `manual` (`Command::Compact`)
    /// also reports when there is nothing to compact. The notes are asked
    /// for in the conversation itself ([`Self::notes_in_place`]); when it
    /// no longer fits a request (`fits: false`, after an overflow), or the
    /// reply is no use, the conversation is retold to fresh requests
    /// ([`Self::notes_retold`]).
    fn compact(&mut self, model: &Model, manual: bool, fits: bool) -> Compacted {
        let failed = |agent: &mut Self, error: String| {
            (agent.emit)(Event::Compaction(CompactionEvent::Failed { error }));
            Compacted::Failed
        };
        let branch = match self.log.branch() {
            Ok(branch) => branch,
            Err(error) => return failed(self, format!("Can't read the session: {error:#}")),
        };
        let settings = self.shared.live_settings().compaction;
        let Some(plan) = plan_compaction(&branch, &settings, Some(model)) else {
            if manual {
                failed(self, "Nothing to compact yet: the conversation fits in the part kept verbatim.".into());
            }
            return Compacted::Nothing;
        };
        let before = match self.log.context() {
            Ok(context) => self.context_tokens(&context.messages).max(plan.tokens_before),
            Err(_) => plan.tokens_before,
        };
        let summarized = plan.to_summarize.iter().chain(&plan.turn_prefix);
        let turns = summarized.clone().filter(|message| matches!(message, Message::User(_))).count();
        let messages = summarized.count();
        (self.emit)(Event::Compaction(CompactionEvent::Started { turns }));
        (self.emit)(Event::Compaction(CompactionEvent::Progress { messages, written: 0, expected: NOTES_TOKENS }));
        let auth = match self.auth(model) {
            Ok(auth) => auth,
            Err(error) => return failed(self, error),
        };
        let in_place = if fits { self.notes_in_place(model, &auth, &settings, messages) } else { Ok(None) };
        let summary = match in_place {
            Ok(Some(notes)) => Ok(assemble_summary(&plan, Some(&notes), None)),
            Ok(None) => self.notes_retold(&plan, model, &auth, &settings, messages),
            Err(stopped) => Err(stopped),
        };
        let summary = match summary {
            Ok(summary) => summary,
            Err(NoNotes::Aborted) => {
                failed(self, ABORTED.into());
                return Compacted::Aborted;
            },
            Err(NoNotes::Failed(reason)) => return failed(self, reason),
        };
        let kept = branch.iter().position(|entry| entry.id == plan.first_kept_entry_id).unwrap_or(branch.len());
        let kept_turns = branch[kept..]
            .iter()
            .filter(|entry| matches!(entry.body, EntryBody::Message { message: Message::User(_) }))
            .count();
        self.persist(EntryBody::Compaction {
            summary: summary.clone(),
            first_kept_entry_id: plan.first_kept_entry_id.clone(),
            tokens_before: before,
        });
        self.last_compaction = Some(now_ms());
        // The prompt it was keeping is no longer the conversation's.
        self.kept_warm = None;
        let after = match self.log.context() {
            Ok(context) => self.context_tokens(&context.messages),
            Err(_) => 0,
        };
        self.carried = 0.0;
        self.cached = None;
        (self.emit)(Event::Compaction(CompactionEvent::Done { before, after, kept_turns, summary }));
        self.emit_usage(Some(after));
        Compacted::Done
    }

    /// The notes, asked for at the end of the conversation as it stands.
    /// The request repeats the conversation's last one and adds one
    /// message, so the provider reads all of it from its cache (a retelling
    /// is sent at the full input price), and the model writes from
    /// everything it saw rather than from tool results cut to 2 000
    /// characters. `None` when the reply is no use: it failed, was cut off,
    /// or went on with the work instead of writing notes.
    fn notes_in_place(
        &mut self,
        model: &Model,
        auth: &ResolvedAuth,
        settings: &CompactionSettings,
        condensing: usize,
    ) -> Result<Option<String>, NoNotes> {
        self.ensure_tools();
        let Ok(context) = self.log.context() else { return Ok(None) };
        let mut messages = context.messages;
        messages.push(Message::User(UserMessage {
            content: vec![Content::Text { text: COMPACTION_IN_PLACE_PROMPT.trim().to_owned(), text_signature: None }],
            timestamp: now_ms(),
        }));
        let context =
            Context { system: self.system.clone(), messages, tools: self.tools.iter().map(|tool| tool.spec()).collect() };
        // The conversation's own options: another effort would miss the cache.
        let options = self.request_options(Some(summary_max_tokens(settings)));
        let Some(replies) = self.complete_all(model, vec![(context, options)], auth, Some(condensing)) else {
            return Err(NoNotes::Aborted);
        };
        let Some(reply) = replies.into_iter().next() else { return Ok(None) };
        Ok(in_place_notes(&reply))
    }

    /// The summary from a retelling: the part to drop as a transcript in a
    /// fresh request (and the start of a split turn in a second one), tool
    /// results cut short, clamped to what fits.
    fn notes_retold(
        &mut self,
        plan: &CompactionPlan,
        model: &Model,
        auth: &ResolvedAuth,
        settings: &CompactionSettings,
        messages: usize,
    ) -> Result<String, NoNotes> {
        let (history, prefix) = summary_requests(plan, model, settings);
        let effort = clamp_effort(model, Some(Effort::High));
        let requests: Vec<Option<(Context, StreamOptions)>> = [history, prefix]
            .into_iter()
            .map(|request| {
                request.map(|r| {
                    let options = StreamOptions {
                        max_tokens: Some(r.max_tokens),
                        effort,
                        // Nothing sends this transcript again: caching it
                        // would cost a write and never a read.
                        cache: CacheRetention::None,
                        abort: self.abort.clone(),
                        session_id: Some(self.cache_key.clone()),
                        ..StreamOptions::default()
                    };
                    (Context { system: r.system, messages: r.messages, tools: Vec::new() }, options)
                })
            })
            .collect();
        let Some(replies) = self.complete_all(model, requests.iter().flatten().cloned().collect(), auth, Some(messages))
        else {
            return Err(NoNotes::Aborted);
        };
        let mut replies = replies.into_iter();
        let mut texts = Vec::new();
        for request in &requests {
            let text = match request {
                Some(_) => {
                    let Some(reply) = replies.next() else {
                        return Err(NoNotes::Failed("The model returned no summary.".into()));
                    };
                    if matches!(reply.stop_reason, StopReason::Length | StopReason::Error | StopReason::Aborted) {
                        return Err(NoNotes::Failed(reply.error_message.unwrap_or_else(|| "the summary was cut off".into())));
                    }
                    Some(text_of(&reply.content))
                },
                None => None,
            };
            texts.push(text);
        }
        Ok(assemble_summary(plan, texts[0].as_deref(), texts[1].as_deref()))
    }

    /// Run requests without showing them and add what they used to the
    /// totals; `None` when aborted. `notes`: they write a compaction's notes
    /// condensing that many messages, reported as
    /// [`CompactionEvent::Progress`] as their text streams in.
    fn complete_all(
        &mut self,
        model: &Model,
        requests: Vec<(Context, StreamOptions)>,
        auth: &ResolvedAuth,
        notes: Option<usize>,
    ) -> Option<Vec<AssistantMessage>> {
        let mut ids = Vec::new();
        for (context, options) in requests {
            self.requests += 1;
            ids.push(self.requests);
            spawn_stream(
                self.shared.providers.clone(),
                model.clone(),
                Arc::new(context),
                options,
                auth.clone(),
                self.tx.clone(),
                self.requests,
            );
        }
        let mut replies: Vec<Option<AssistantMessage>> = vec![None; ids.len()];
        // Characters of notes written, and when progress last went out (a
        // few times a second is enough for a bar).
        let mut written = 0u64;
        let mut reported = Instant::now();
        while replies.iter().any(Option::is_none) {
            if self.abort.is_aborted() {
                return None;
            }
            match self.next(None) {
                Some(Inbox::Stream(id, StreamEvent::Done(mut message))) => {
                    if let Some(at) = ids.iter().position(|known| *known == id) {
                        self.account_aside(model, &mut message);
                        replies[at] = Some(message);
                    }
                },
                Some(Inbox::Stream(id, StreamEvent::TextDelta { delta, .. })) => {
                    let Some(messages) = notes.filter(|_| ids.contains(&id)) else { continue };
                    written += delta.chars().count() as u64;
                    if reported.elapsed() >= NOTES_PROGRESS_EVERY {
                        reported = Instant::now();
                        let written = written.div_ceil(4);
                        (self.emit)(Event::Compaction(CompactionEvent::Progress { messages, written, expected: NOTES_TOKENS }));
                    }
                },
                Some(Inbox::Stream(..)) | None => {},
                Some(other) => self.background(other),
            }
        }
        Some(replies.into_iter().flatten().collect())
    }

    /// The context size: the newest reported usage since the last
    /// compaction, plus an estimate of what came after it.
    fn context_tokens(&self, messages: &[Message]) -> u64 {
        let anchor = messages.iter().rposition(|message| match message {
            Message::Assistant(a) => {
                usage_tokens(&a.usage) > 0 && self.last_compaction.is_none_or(|at| a.timestamp > at)
            },
            _ => false,
        });
        match anchor {
            Some(at) => {
                let Message::Assistant(a) = &messages[at] else { unreachable!() };
                usage_tokens(&a.usage) + messages[at + 1..].iter().map(estimate_tokens).sum::<u64>()
            },
            None => {
                self.fixed_tokens() + messages.iter().map(estimate_tokens).sum::<u64>()
            },
        }
    }

    // ===== tools =====

    /// The system prompt and tools of the first request, built as a turn
    /// would build them (the model chosen, MCP frozen); nothing is sent.
    pub(crate) fn preview(mut self) -> (Vec<String>, Vec<ToolSpec>) {
        self.restore();
        self.ensure_tools();
        (self.system.clone(), self.tools.iter().map(|tool| tool.spec()).collect())
    }

    /// Queue a note about tools `server` added after the session's MCP set
    /// was frozen (before the freeze there's nothing to announce).
    fn note_late_mcp_tools(&mut self, server: &str) {
        let (Some(snapshot), Some(hub)) = (self.shared.frozen_mcp(), &self.shared.mcp) else { return };
        if !self.mcp.allows_server(server) {
            return;
        }
        if let Some(note) = snapshot.late_tools_note(server, hub)
            && self.mcp_noted.get(server) != Some(&note)
        {
            self.mcp_noted.insert(server.to_owned(), note.clone());
            self.mcp_notes.push(note);
        }
    }

    /// Build the tool list and the system prompt (again after a model
    /// change). MCP comes from the session's frozen snapshot, so both stay
    /// byte-identical from turn to turn and between the lead and workers.
    fn ensure_tools(&mut self) {
        if !self.tools_dirty {
            return;
        }
        self.tools_dirty = false;
        let mcp = self.shared.mcp_view(&self.mcp, self.model.as_ref());
        let mut tools = self.local_tools.clone();
        // `web` searches with what this agent's model can search with.
        if let Some(tool) = tools.iter_mut().find(|tool| tool.spec().name == web::NAME) {
            let search = self.model.as_ref().and_then(|model| self.shared.web_searcher(model));
            *tool = Arc::new(WebTool::new(search));
        }
        // Tools that differ by model (`edit` leads with the format this
        // agent's model handles best).
        let model_id = self.model.as_ref().map(|model| &*model.id);
        for tool in &mut tools {
            if let Some(fitted) = tool.for_model(model_id) {
                *tool = fitted;
            }
        }
        // The session's list, the same for its lead and every helper (they
        // share the prompt cache): the lead's core tools fitted to this
        // model, Flock's coordination tools in a user's flow of several
        // agents, the lead's MCP tools. What this agent wasn't given is
        // refused when called; everything else of its own is on demand
        // behind `tool`; its `yield` ends the list.
        let compiled = self.shared.flow();
        let subagent = self.child.is_some();
        let root = compiled.entry.clone().filter(|_| compiled.mode == RunMode::Entry);
        // A flow without a lead (its run conducts the agents): each lists its own.
        let lead_tools = match &root {
            Some(_) => self.shared.agent_tools(&compiled, root.as_ref(), 0),
            None => tools.clone(),
        };
        let mut listed: Vec<ToolSpec> = gateway::CORE
            .iter()
            .filter_map(|name| lead_tools.iter().find(|tool| tool.spec().name == *name))
            .map(|tool| tool.for_model(model_id).map_or_else(|| tool.spec(), |fitted| fitted.spec()))
            .collect();
        let team = match &root {
            Some(_) => !compiled.children_of(root.as_ref()).is_empty(),
            None => subagent,
        };
        if !compiled.is_builtin() && team {
            let flock = crate::tools::message::NAMES
                .iter()
                .filter_map(|name| tools.iter().find(|tool| tool.spec().name == *name).map(|tool| tool.spec()));
            listed.extend(flock.collect::<Vec<_>>());
        }
        let lead_grant = match root.as_deref() {
            Some(node) => compiled.agent(node).map_or(McpAllow::All, |agent| agent.mcp.clone()),
            None => self.mcp.clone(),
        };
        let lead_mcp = self.shared.mcp_view(&lead_grant, self.model.as_ref());
        listed.extend(lead_mcp.iter().flat_map(|snapshot| snapshot.tools.iter().map(|tool| tool.spec())));
        let tail = tools.iter().position(|tool| tool.spec().name == "yield").map(|at| tools.remove(at));
        tools.extend(mcp.iter().flat_map(|snapshot| snapshot.tools.iter().cloned()));
        let (tools, gateway) = gateway::layout(&listed, tools, tail);
        if let Some(previous) = &self.gateway {
            gateway.carry_taught(previous);
        }
        self.tools = tools;
        self.gateway = Some(gateway);
        let on_demand = self.gateway.as_ref().map(|gateway| gateway.specs()).unwrap_or_default();
        let main = self.run_ctx.paths.as_ref().map(|paths| paths.to_main(&self.cwd));
        let (mut system, skill_warnings) = system_prompt(
            &self.shared,
            &self.cwd,
            main.as_deref(),
            &self.tools,
            on_demand,
            subagent,
            self.model.as_ref(),
            mcp.as_deref(),
            self.node.as_ref(),
            self.leads,
        );
        // The lead's notices only: every worker would repeat them.
        if self.child.is_none() {
            for warning in skill_warnings {
                if self.skills_warned.insert(warning.clone()) {
                    self.notice(NoticeLevel::Warning, warning);
                }
            }
        }
        // A subagent's head is its lead's, byte for byte (one cache entry).
        if let (Some(lead), Some(head)) = (&self.static_block, system.first_mut()) {
            head.clone_from(lead);
        }
        system.extend(self.role.clone());
        let flock = self.flock.as_ref().map(|flock| flock.prompt_block());
        system.push(agent_prompt(&self.cwd, flock.as_deref()));
        self.system = system;
    }

    fn find_tool(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.iter().find(|tool| tool.spec().name == name).cloned()
    }

    /// A tool a call may run: a listed one, or an on-demand one called by
    /// its own name.
    fn callable(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.find_tool(name).or_else(|| self.gateway.as_ref()?.find(name))
    }

    /// What a call runs: a `tool` call that names a tool with what it
    /// needs is that tool's call; anything else stays as it is (a `tool`
    /// call that doesn't resolve runs as itself, and says why).
    fn through_gateway(&self, name: &str, args: &Json) -> Option<(String, Json)> {
        if name != gateway::RUN {
            return None;
        }
        let (_, target, inner) = self.gateway.as_ref()?.resolve(args).ok()?;
        Some((target, inner))
    }

    /// Calls whose arguments came as text (JSON that didn't parse) that a
    /// repair makes fit their tool's schema run repaired, and are kept so:
    /// what each repair fixed, for the session's record.
    fn repair_calls(&self, message: &mut AssistantMessage) -> Vec<Json> {
        let mut records = Vec::new();
        for block in &mut message.content {
            let Content::ToolCall { id, name, arguments: args, .. } = block else { continue };
            let Json::String(raw) = &*args else { continue };
            let Some(repaired) = arguments::repair(raw) else { continue };
            if !self.fits_call(name, &repaired.value) {
                continue;
            }
            log::debug!("repaired the arguments of `{name}` call {id}: {}", repaired.fixes.join(", "));
            records.push(arguments::record(id, name, &repaired.fixes));
            *args = repaired.value;
        }
        records
    }

    /// Whether `args` fit the schema of the tool `name` (and of the tool
    /// a `tool` call runs).
    fn fits_call(&self, name: &str, args: &Json) -> bool {
        let fits = |tool: Option<Arc<dyn Tool>>, args: &Json| tool.is_some_and(|tool| arguments::fits(&tool.spec().parameters, args));
        if !fits(self.callable(name), args) {
            return false;
        }
        match self.through_gateway(name, args) {
            Some((target, inner)) => fits(self.callable(&target), &inner),
            None => name != gateway::RUN,
        }
    }

    /// The names a call may use: listed and on-demand tools.
    fn callable_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.tools.iter().map(|tool| tool.spec().name).collect();
        names.extend(self.gateway.iter().flat_map(|gateway| gateway.names()));
        names
    }

    /// `calls` as they run: gateway calls as the tool they name.
    fn resolved_calls(&self, calls: &[(String, String, Json)]) -> Vec<(String, String, Json)> {
        calls
            .iter()
            .map(|(id, name, args)| match self.through_gateway(name, args) {
                Some((target, inner)) => (id.clone(), target, inner),
                None => (id.clone(), name.clone(), args.clone()),
            })
            .collect()
    }

    /// The spawner `task` gets, unless this agent is as deep as it goes.
    fn spawner(&self) -> Option<Arc<Spawner>> {
        if self.depth + 1 > self.shared.flow().max_depth() {
            return None;
        }
        Some(Arc::new(Spawner {
            shared: self.shared.clone(),
            cwd: self.cwd.clone(),
            model: self.model.clone(),
            // An agent without an effort of its own thinks as hard as the
            // lead did when it handed the work out.
            effort: self.sent_with.or(self.effort),
            // An Auto lead's helpers start at its level and run Auto too.
            auto: self.auto.as_ref().map(auto_effort::AutoEffort::for_helper),
            policy: self.policy.clone(),
            depth: self.depth,
            registry: self.registry.clone(),
            snapshots: self.run_ctx.snapshots.clone(),
            artifacts_dir: self.run_ctx.artifacts_dir.clone(),
            scratch: self.run_ctx.scratch.clone(),
            flock: self.flock.clone(),
            background_abort: self.children_abort.clone(),
            desk: self.desk.clone(),
            parent: self.agent_name.clone(),
            session: self.session_of.clone().unwrap_or_else(|| {
                self.log.session().map_or_else(|| self.cache_key.clone(), |id| id.to_string())
            }),
            calls: Arc::default(),
            node: self.node.clone(),
            run: self.flow_run.clone(),
            static_block: self.system.first().cloned(),
            review_asked: self.review_asked,
        }))
    }

    /// Run one batch: shared calls together, an exclusive call alone, each
    /// approved first; `why` is what the message making them said.
    /// Returns a result for every call, in call order.
    fn run_batch(&mut self, calls: Vec<(String, String, Json)>, why: Option<String>) -> Vec<ToolResultMessage> {
        self.batches += 1;
        self.run_ctx.checks.set_step(self.batches);
        let calls = calls
            .into_iter()
            .map(|(id, called, args)| {
                let item = self.tool_items.remove(&id).unwrap_or_else(|| self.tool_item(&called, &args));
                // A multi-file `write` whose JSON broke writes what parsed.
                let salvaged = match &args {
                    Json::String(raw) if called == crate::tools::write::NAME => arguments::salvage_files(raw),
                    _ => None,
                };
                let (args, note) = salvaged.unwrap_or((args, None));
                // A gateway call runs as the tool it names, from approval on.
                let (name, args) = self.through_gateway(&called, &args).unwrap_or_else(|| (called.clone(), args));
                Call { id, called, name, args, item, started: None, exclusive: false, output: None, note }
            })
            .collect();
        // The calls run with the spawner their agents started early with.
        let spawner = self.early.clone().or_else(|| self.spawner());
        let mut batch = Batch {
            id: self.batches,
            calls,
            next: 0,
            running: 0,
            exclusive: false,
            writing: Vec::new(),
            spawner,
            turns: HashMap::new(),
            why,
        };
        loop {
            self.recheck_pending(&batch);
            self.take_answers(&mut batch);
            if self.abort.is_aborted() {
                break;
            }
            // A steer skips what hasn't started (interruptMode immediate).
            if !self.steering.is_empty() && self.approval.is_none() {
                while batch.next < batch.calls.len() {
                    let at = batch.next;
                    self.finish_call(&mut batch.calls[at], error_output(SKIPPED.into()));
                    batch.next += 1;
                }
            }
            self.schedule(&mut batch);
            if self.approval.is_none() && batch.running == 0 && batch.next >= batch.calls.len() {
                break;
            }
            let Some(message) = self.next(None) else { continue };
            self.batch_message(&mut batch, message);
        }
        if self.abort.is_aborted() {
            self.reject_pending();
            let deadline = Instant::now() + ABORT_GRACE;
            while batch.running > 0 && Instant::now() < deadline {
                if let Some(message) = self.next(Some(deadline)) {
                    self.batch_message(&mut batch, message);
                }
            }
            for call in &mut batch.calls {
                if call.output.is_none() {
                    let why = if self.cut_off() { Unran::Closed } else { Unran::Stopped { running: call.started.is_some() } };
                    let output = error_output(unran_text(why));
                    self.finish_call(call, output);
                }
            }
        }
        // The calls have run: what they didn't adopt goes.
        self.settle_early();
        batch
            .calls
            .into_iter()
            .map(|call| {
                let output = call.output.expect("every call has a result");
                ToolResultMessage {
                    tool_call_id: call.id,
                    tool_name: call.called,
                    content: output.content,
                    is_error: output.is_error,
                    timestamp: now_ms(),
                }
            })
            .collect()
    }

    fn batch_message(&mut self, batch: &mut Batch, message: Inbox) {
        match message {
            Inbox::ToolDone { batch: id, index, output } if id == batch.id => {
                batch.running -= 1;
                batch.writing.retain(|(at, _)| *at != index);
                let call = &mut batch.calls[index];
                if call.exclusive {
                    batch.exclusive = false;
                }
                self.finish_call(call, output);
            },
            Inbox::ToolProgress { batch: id, index, text } if id == batch.id => {
                let item = &mut batch.calls[index].item;
                push_tail(&mut item.output, &text);
                (self.emit)(Event::ItemUpdated(Item::Tool(item.clone())));
            },
            Inbox::ToolCard { batch: id, index, card } if id == batch.id => {
                let item = &mut batch.calls[index].item;
                item.card = Some(card);
                (self.emit)(Event::ItemUpdated(Item::Tool(item.clone())));
            },
            Inbox::Ask { questions, reply } => self.start_ask(questions, reply),
            other => self.background(other),
        }
    }

    /// Start what can start: up to an exclusive call, or an approval.
    fn schedule(&mut self, batch: &mut Batch) {
        while self.approval.is_none() && batch.next < batch.calls.len() {
            let at = batch.next;
            let (name, args) = (batch.calls[at].name.clone(), batch.calls[at].args.clone());
            let Some(tool) = self.callable(&name) else {
                let error = match &self.gateway {
                    Some(gateway) => format!(
                        "Tool `{name}` is not available. On demand through `tool`: {}.",
                        gateway.names().join(", ")
                    ),
                    None => format!("Tool `{name}` is not available."),
                };
                self.finish_call(&mut batch.calls[at], error_output(error));
                batch.next += 1;
                continue;
            };
            if !args.is_object() {
                let error = arguments::invalid(&name, &args);
                self.finish_call(&mut batch.calls[at], error_output(error));
                batch.next += 1;
                continue;
            }
            let mode = tool.concurrency(&args);
            if batch.waits(&mode) {
                return;
            }
            let (target, target_args, tier) = self.judged(&*tool, &name, &args);
            match self.policy.decide_call(&target, &target_args, &tier, Some(&self.cwd)) {
                Decision::Allow => {
                    let exclusive = mode == Concurrency::Exclusive;
                    self.start_call(batch, at, tool, mode);
                    if exclusive {
                        return;
                    }
                },
                Decision::Deny(reason) => {
                    self.finish_call(&mut batch.calls[at], error_output(reason));
                    batch.next += 1;
                },
                Decision::Prompt { .. } if self.headless && self.desk.is_none() => {
                    let error = format!(
                        "Tool `{target}` needs approval, and this agent runs without anyone to give it. \
                         Do the work another way, or report that it needs the parent to run it."
                    );
                    self.finish_call(&mut batch.calls[at], error_output(error));
                    batch.next += 1;
                },
                Decision::Prompt { reason } => {
                    self.approvals_requested += 1;
                    let mut request = crate::permissions::request::describe(&target, &target_args, tier.tier, Some(&self.cwd), batch.why.clone());
                    if let Some(ToolCard::Mcp(card)) = &batch.calls[at].item.card {
                        crate::permissions::request::of_mcp_server(&mut request, card);
                    }
                    let request = Box::new(request);
                    let call = &batch.calls[at];
                    let detail = approval_detail(&target, &target_args);
                    // "GitHub · create issue in doveide/dove", not the tool's code name.
                    let asked = request.server.as_ref().map_or_else(|| call.item.title.clone(), |server| format!("{server} · {}", request.subject));
                    match (&self.desk, &self.agent_name) {
                        // A subagent: the session's UI answers, in turn.
                        (Some(desk), Some(name)) if self.headless => {
                            let id: Arc<str> = format!("{name}-approval-{}", self.approvals_requested).into();
                            let title = format!("[{name}] {asked}");
                            let mut approval = approval_request(&id, &target, &title, detail, reason.as_deref(), None);
                            approval.request = Some(request);
                            // Its own transcript shows it too (its watch
                            // view), tied to its tool item; same id.
                            let mut own = approval.clone();
                            own.tool = Some(call.item.id.clone());
                            (self.emit)(Event::ApprovalRequested(own));
                            desk.request(approval, self.tx.clone());
                            self.approval = Some(PendingApproval { id, index: at, grant: reason.is_none() });
                        },
                        _ => {
                            let id: Arc<str> = format!("approval-{}", self.approvals_requested).into();
                            let mut approval = approval_request(
                                &id,
                                &target,
                                &asked,
                                detail,
                                reason.as_deref(),
                                Some(call.item.id.clone()),
                            );
                            approval.request = Some(request);
                            self.approval = Some(PendingApproval { id, index: at, grant: reason.is_none() });
                            (self.emit)(Event::ApprovalRequested(approval));
                        },
                    }
                    self.set_status(Status::NeedsYou);
                    return;
                },
            }
        }
    }

    /// What the policy judges of a call of `tool` (named `name`) with
    /// `args`: the tool it runs (a gateway call, `mcp_call`, as the tool it
    /// names), its arguments and its tier.
    fn judged(&self, tool: &dyn Tool, name: &str, args: &Json) -> (String, Json, ToolTier) {
        let (target, target_args) = tool.delegate(args).unwrap_or_else(|| (name.to_owned(), args.clone()));
        let mut tier = tool.tier_in(args, &self.cwd);
        // Scratch files in the session's temp folder change nothing of
        // the user's: no edit approval for them.
        if tier.tier == Tier::Write
            && tier.override_reason.is_none()
            && crate::guards::behaviour::writes_only_scratch(&target, &target_args, &self.cwd, &self.run_ctx.scratch)
        {
            tier.tier = Tier::Read;
        }
        (target, target_args, tier)
    }

    /// The mode changed while a call waits on the user (the task switched
    /// to Always allow): the call is judged again, and one the new mode
    /// lets run is allowed once; one it still asks about (a critical
    /// command) keeps waiting.
    fn recheck_pending(&mut self, batch: &Batch) {
        if !std::mem::take(&mut self.mode_changed) {
            return;
        }
        let Some(pending) = &self.approval else { return };
        let call = &batch.calls[pending.index];
        let Some(tool) = self.callable(&call.name) else { return };
        let (target, target_args, tier) = self.judged(&*tool, &call.name, &call.args);
        if self.policy.decide_call(&target, &target_args, &tier, Some(&self.cwd)) != Decision::Allow {
            return;
        }
        let id = pending.id.clone();
        // A worker's request shows on the session's desk: taken back there.
        if self.headless
            && let Some(desk) = &self.desk
        {
            desk.withdraw(&id);
        }
        self.answers.push_front((id, ALLOW_ONCE.into()));
    }

    fn start_call(&mut self, batch: &mut Batch, at: usize, tool: Arc<dyn Tool>, mode: Concurrency) {
        let exclusive = mode == Concurrency::Exclusive;
        batch.next = at + 1;
        batch.running += 1;
        batch.exclusive |= exclusive;
        if let Concurrency::Files(paths) = mode {
            batch.writing.push((at, paths));
        }
        let call = &mut batch.calls[at];
        call.exclusive = exclusive;
        call.started = Some(Instant::now());
        call.item.status = ToolStatus::Running;
        (self.emit)(Event::ItemUpdated(Item::Tool(call.item.clone())));
        // Its own abort, linked to the turn's: the user can stop it alone.
        let abort = self.shared.stops.start(self.agent_name.as_deref(), &call.item.id, &self.abort);
        let (tx, run_ctx, spawner) = (self.tx.clone(), self.run_ctx.clone(), batch.spawner.clone());
        let (id, item_id, name, batch_id) = (call.id.clone(), call.item.id.clone(), call.name.clone(), batch.id);
        let agent = self.agent_name.clone();
        let turn = Arc::new(Turn::default());
        let after = batch.turns.insert(name.clone(), turn.clone());
        let args = match &run_ctx.paths {
            Some(paths) => paths.args_to_copy(call.args.clone()),
            None => call.args.clone(),
        };
        let failed = tx.clone();
        let spawned = thread::Builder::new().name(format!("dove-tool-{name}")).spawn(move || {
            let progress_tx = tx.clone();
            let progress = move |text: &str| {
                let _ = progress_tx.send(Inbox::ToolProgress { batch: batch_id, index: at, text: text.to_owned() });
            };
            let card_tx = tx.clone();
            let card = move |card: ToolCard| {
                let _ = card_tx.send(Inbox::ToolCard { batch: batch_id, index: at, card });
            };
            let cx = ToolCx {
                cwd: &run_ctx.cwd,
                call_id: &id,
                item_id: &item_id,
                agent: agent.as_deref(),
                abort: &abort,
                progress: &progress,
                card: &card,
                snapshots: &run_ctx.snapshots,
                ui: &*run_ctx.ui,
                spawner: spawner.as_deref().map(|spawner| spawner as &dyn SubagentSpawner),
                artifacts_dir: &run_ctx.artifacts_dir,
                agent_dir: &run_ctx.agent_dir,
                env: &run_ctx.env,
                scratch: Some(&run_ctx.scratch),
                after: after.as_deref(),
                checks: &run_ctx.checks,
            };
            let output = catch_unwind(AssertUnwindSafe(|| tool.run(args, &cx)))
                .unwrap_or_else(|_| error_output(format!("Tool `{name}` crashed.")));
            turn.finish();
            let _ = tx.send(Inbox::ToolDone { batch: batch_id, index: at, output });
        });
        if let Err(error) = spawned {
            if let Some(turn) = batch.turns.get(&batch.calls[at].name) {
                turn.finish();
            }
            let output = error_output(format!("Can't start the tool: {error}"));
            let _ = failed.send(Inbox::ToolDone { batch: batch.id, index: at, output });
        }
    }

    fn finish_call(&mut self, call: &mut Call, mut output: ToolOutput) {
        if self.shared.stops.end(self.agent_name.as_deref(), &call.item.id) {
            let text = crate::stops::stopped_text(&call.name, &text_of(&output.content));
            output = ToolOutput { details: output.details, ..error_output(text) };
        }
        if let Some(note) = call.note.take() {
            match output.content.iter_mut().find_map(|block| match block {
                Content::Text { text, .. } => Some(text),
                _ => None,
            }) {
                Some(text) => *text = format!("{note}\n{text}"),
                None => output.content.insert(0, Content::Text { text: note, text_signature: None }),
            }
        }
        let item = &mut call.item;
        item.status = if output.is_error { ToolStatus::Failed } else { ToolStatus::Done };
        item.output = tail(text_of(&output.content));
        // What an agent handed in shows as its result, not the receipt.
        if call.name == yield_::NAME && !output.is_error {
            item.output = yield_::handed_in(&call.args);
        }
        if let Some(diff) = &output.details.diff {
            item.diff = Some(diff.clone());
        }
        if !output.details.locations.is_empty() {
            item.locations = output.details.locations.clone();
        }
        if let Some(card) = &output.details.card {
            item.card = Some(card.clone());
        }
        if let Some(card) = &item.card {
            self.cards.push((call.id.clone(), card.clone()));
        }
        item.exit = output.details.exit;
        item.duration = call.started.map(|started| started.elapsed());
        (self.emit)(Event::ItemUpdated(Item::Tool(item.clone())));
        // Each further file the call changed shows as an edit of its own, so
        // the Changes card lists it.
        for (n, diff) in output.details.more_diffs.iter().enumerate() {
            let name = diff.path.file_name().map_or_else(|| diff.path.display().to_string(), |name| name.to_string_lossy().into_owned());
            (self.emit)(Event::ItemUpdated(Item::Tool(ToolCall {
                id: format!("{}-{}", item.id, n + 2).into(),
                kind: ToolKind::Edit,
                title: format!("{} ({name})", item.title),
                status: item.status,
                output: String::new(),
                locations: vec![diff.path.clone()],
                diff: Some(diff.clone()),
                duration: item.duration,
                card: None,
                input: None,
                exit: None,
            })));
        }
        for image in &output.details.images {
            self.show_image(image.clone());
            self.shown.push(image.clone());
        }
        if let Some(usage) = &output.details.usage {
            self.usage_add(usage);
            self.emit_usage(None);
        }
        if let Some(items) = &output.details.plan {
            self.show_plan(items);
            self.plan = items.clone();
            if let Some(auto) = &mut self.auto {
                auto.plan(items.len());
            }
        }
        // A data-less section takes the last assistant turn's text.
        let section_text = match &output.details.yielded {
            Some(Yielded::Section { data: None, .. }) if self.child.is_some() => {
                Some(Json::String(self.last_assistant_text()))
            },
            _ => None,
        };
        if let (Some(child), Some(yielded)) = (&mut self.child, &output.details.yielded) {
            match yielded {
                Yielded::Section { labels, data } => {
                    let data = data.clone().or(section_text).unwrap_or(Json::Null);
                    for label in labels {
                        child.sections.push((label.clone(), data.clone()));
                    }
                },
                terminal => {
                    if child.yielded.is_none() {
                        child.yielded = Some(terminal.clone());
                    }
                },
            }
        }
        let mut diffs: Vec<_> = output.details.diff.iter().cloned().collect();
        diffs.extend(output.details.more_diffs.iter().cloned());
        if !output.is_error && !diffs.is_empty() {
            self.learn_edits(&call.id, &diffs);
            // Live Share: teammates hear of the change (nothing when no
            // repository is shared).
            let team = crate::team::state::registry();
            for diff in &diffs {
                team.local_changed(&diff.path);
            }
        }
        if self.guards.is_on() {
            self.ran_calls.push(RanCall {
                id: call.id.clone(),
                name: call.name.clone(),
                args: call.args.clone(),
                is_error: output.is_error,
                output: text_of(&output.content),
                diffs,
                plan: output.details.plan.is_some(),
                item: call.item.id.clone(),
            });
        }
        call.output = Some(output);
    }

    fn show_plan(&mut self, items: &[PlanItem]) {
        let entries = items
            .iter()
            .map(|item| PlanEntry {
                text: item.text.clone(),
                status: match item.status {
                    PlanState::Doing => PlanStatus::InProgress,
                    PlanState::Done | PlanState::Dropped => PlanStatus::Done,
                    PlanState::Todo | PlanState::Blocked => PlanStatus::Pending,
                },
            })
            .collect();
        let plan = Item::Plan { id: PLAN_ID.into(), entries };
        if self.plan_shown {
            (self.emit)(Event::ItemUpdated(plan));
        } else {
            self.plan_shown = true;
            (self.emit)(Event::ItemAdded(plan));
        }
    }

    /// A resumed agent's plan, as its calls left it: the tool goes on with
    /// it and the chat shows it again.
    fn restore_plan(&mut self, branch: &[Entry]) {
        let items = plan::replay(branch);
        if items.is_empty() {
            return;
        }
        self.show_plan(&items);
        self.plan = items;
        self.install_plan();
    }

    /// A `plan` tool over the plan so far, for one built fresh (after a
    /// resume or a flow change) that would start empty.
    fn install_plan(&mut self) {
        if self.plan.is_empty() {
            return;
        }
        if let Some(tool) = self.local_tools.iter_mut().find(|tool| tool.spec().name == plan::NAME) {
            *tool = Arc::new(PlanTool::with_items(self.plan.clone()));
            self.tools_dirty = true;
        }
    }

    /// Apply the answers that came in: the pending approval, `ask`.
    fn take_answers(&mut self, batch: &mut Batch) {
        while let Some((id, option)) = self.answers.pop_front() {
            if self.approval.as_ref().is_some_and(|pending| pending.id == id) {
                let Some(pending) = self.approval.take() else { continue };
                (self.emit)(Event::ApprovalResolved { id });
                self.set_status(Status::Working);
                let at = pending.index;
                let call = &batch.calls[at];
                let (name, args) = (call.name.clone(), call.args.clone());
                match crate::approval::answer(&option) {
                    answer @ (crate::approval::Answer::Allow | crate::approval::Answer::AllowAlways | crate::approval::Answer::AllowWith(_)) => {
                        let (target, target_args) = self.effective_call(&name, &args);
                        // A grant the dialog didn't offer (a safety
                        // override's) allows this call once.
                        if answer == crate::approval::Answer::AllowAlways && pending.grant {
                            // Any website, for this task only: every way of
                            // reaching the internet, not the tool (a `bash`
                            // grant would let any command run unasked).
                            let request = crate::permissions::request::describe(&target, &target_args, Tier::Exec, None, None);
                            let grant = if request.kind == dove_agent_model::RequestKind::Internet { crate::approval::INTERNET_GRANT } else { target.as_str() };
                            self.policy.grant(grant);
                            self.keep_grant(grant);
                        }
                        // The user's own version of the command runs
                        // instead, wherever the call carries it (a `tool`
                        // call passes it on); if it can't, nothing runs.
                        if let crate::approval::Answer::AllowWith(command) = answer {
                            let old = crate::permissions::shell_command(&target, &target_args).map(str::to_owned);
                            let replaced = old.as_deref().map(|old| (old, with_command(&args, old, command))).filter(|(_, new)| {
                                let (target, target_args) = self.effective_call(&name, new);
                                crate::permissions::shell_command(&target, &target_args) == Some(command)
                            });
                            let call = &mut batch.calls[at];
                            let Some((old, new)) = replaced else {
                                self.finish_call(call, error_output("Not run: it couldn't be run as the command the user chose.".to_owned()));
                                batch.next = at + 1;
                                continue;
                            };
                            call.item.title = call.item.title.replace(old, command);
                            call.args = new;
                        }
                        let args = batch.calls[at].args.clone();
                        match self.callable(&name) {
                            Some(tool) => {
                                let mode = tool.concurrency(&args);
                                self.start_call(batch, at, tool, mode);
                            },
                            None => {
                                self.finish_call(&mut batch.calls[at], error_output(format!("Tool `{name}` is not available.")));
                                batch.next = at + 1;
                            },
                        }
                    },
                    crate::approval::Answer::Deny(reason) => {
                        let call_id = batch.calls[at].id.clone();
                        self.finish_call(&mut batch.calls[at], error_output(crate::approval::denied(reason)));
                        self.learn_denied(&call_id);
                        batch.next = at + 1;
                    },
                }
                continue;
            }
            let Some(ask) = &mut self.ask else { continue };
            let Some(question) = ask.ids.iter().position(|known| *known == id) else { continue };
            if ask.resolved[question] {
                continue;
            }
            // Anything that answers nothing (Dismiss, a CLI with no input)
            // dismisses this question; the answers to the others stand.
            ask.answers[question] = ask.questions[question].answer(&option);
            ask.resolved[question] = true;
            (self.emit)(Event::ApprovalResolved { id });
            if ask.resolved.iter().all(|resolved| *resolved) {
                let Some(ask) = self.ask.take() else { continue };
                ask.send();
                self.set_status(Status::Working);
            }
        }
    }

    /// `ask`: one dialog per question ([`AskQuestion::approval`]).
    fn start_ask(&mut self, questions: Vec<AskQuestion>, reply: mpsc::Sender<Option<Vec<AskAnswer>>>) {
        if self.headless || self.ask.is_some() {
            let _ = reply.send(None);
            return;
        }
        if questions.is_empty() {
            let _ = reply.send(Some(Vec::new()));
            return;
        }
        self.approvals_requested += 1;
        let round = self.approvals_requested;
        let ids: Vec<Arc<str>> = (0..questions.len()).map(|at| format!("{}{round}-{at}", dove_agent_model::Approval::ASK_ID).into()).collect();
        for (question, id) in questions.iter().zip(&ids) {
            (self.emit)(Event::ApprovalRequested(question.approval(id.clone())));
        }
        let answers = vec![None; questions.len()];
        let resolved = vec![false; questions.len()];
        self.ask = Some(PendingAsk { reply, questions, ids, answers, resolved });
        self.set_status(Status::NeedsYou);
    }

    /// A message arrived while the user was being asked: deny the pending
    /// approval; `ask` gets the answers given so far, the rest dismissed.
    fn deny_pending(&mut self) {
        if let Some(pending) = &self.approval {
            self.answers.push_back((pending.id.clone(), REJECT_ONCE.into()));
        }
        if let Some(ask) = self.ask.take() {
            for (id, resolved) in ask.ids.iter().zip(&ask.resolved) {
                if !resolved {
                    (self.emit)(Event::ApprovalResolved { id: id.clone() });
                }
            }
            ask.send();
        }
    }

    /// Withdraw every dialog (abort, close).
    fn reject_pending(&mut self) {
        if let Some(pending) = self.approval.take() {
            if self.headless
                && let Some(desk) = &self.desk
            {
                desk.withdraw(&pending.id);
            }
            (self.emit)(Event::ApprovalResolved { id: pending.id });
        }
        if let Some(ask) = self.ask.take() {
            let _ = ask.reply.send(None);
            for id in ask.ids {
                (self.emit)(Event::ApprovalResolved { id });
            }
        }
        self.answers.clear();
    }

    // ===== Flock =====

    /// The digest of new mail from other agents, if any.
    fn flock_briefing(&self) -> Option<String> {
        self.flock.as_ref()?.briefing()
    }

    /// Idle with mail: run a turn on it, unless wake-ups are off.
    fn flock_wake(&mut self) {
        let Some(flock) = self.flock.clone() else { return };
        // What dove's closing cut off waits for the user's Resume: mail
        // doesn't go on without it.
        if self.closed || self.interrupted.is_some() {
            return;
        }
        if flock.wakes()
            && let Some(briefing) = flock.briefing()
        {
            self.prompt(UserInput::text(briefing), false);
        } else if self.held.is_some() && flock.running_descendants() == 0 {
            // The last background agent ended without anything to wake
            // for: what was kept for its results is now kept for the user.
            let status = self.held.clone().unwrap_or(Status::Done);
            self.set_held(None);
            self.kept_warm = self.kept_warm.take().map(KeptWarm::into_idle);
            self.stop_kept_commands();
            self.set_status(status);
            self.entry_settled();
        }
    }

    /// The user speaks on the Flock bus as this agent: answers a question
    /// asked of it, or writes to an agent or channel.
    fn speak(&mut self, command: Command) {
        let Some(flock) = self.flock.clone() else {
            self.notice(NoticeLevel::Warning, "This session has no Flock to talk to.".into());
            return;
        };
        let result = match command {
            Command::Answer { question, text, attachments } => match parse_message_ref(&question) {
                Some(id) => flock.answer(id, &bus_body(&text, &attachments)).map(drop),
                None => Err(format!("`{question}` isn't a message id.")),
            },
            Command::Message { to, text, attachments } => match self.ended_child(&to) {
                // Its turn is over, so nothing would read the message: it
                // goes on with it instead.
                Some(node) => match self.spawner() {
                    Some(spawner) => match spawner.send_on(&to, node.as_ref(), bus_body(&text, &attachments)).error {
                        Some(error) => Err(format!("@{to} could not be started again: {error}")),
                        None => Ok(()),
                    },
                    None => Err(format!("@{to} has finished and can't be started again here.")),
                },
                None => flock.send_as_user(&to, &bus_body(&text, &attachments)).map(drop),
            },
            _ => return,
        };
        if let Err(error) = result {
            self.notice(NoticeLevel::Warning, error);
        }
    }

    /// `name`'s flow node when it is an agent this one started whose turn
    /// is over (it finished, failed or was stopped).
    fn ended_child(&self, name: &str) -> Option<Option<NodePath>> {
        let agent = self.registry.get(name.trim_start_matches('@'))?;
        let ended = matches!(agent.status, Status::Done | Status::Failed(_) | Status::Idle);
        (ended && agent.parent.as_deref() == self.agent_name.as_deref()).then_some(agent.node)
    }

    /// Paused by the user ([`Command::Hold`]): wait here, before the next
    /// request, until resumed. `false`: stopped meanwhile.
    fn wait_while_held(&mut self) -> bool {
        while self.shared.hold.holds(self.agent_name.as_deref()) {
            if !self.backoff(Duration::from_millis(100)) {
                return false;
            }
        }
        true
    }

    /// The session's own approval mode (its task's Ask or Always allow),
    /// for this agent and every agent of the session; an unknown name or
    /// `None` follows the config again. A call waiting on the user is
    /// judged again, and so are the workers' waiting on the session's desk.
    /// The session keeps it, so it goes on with it when resumed.
    fn set_approval_mode(&mut self, mode: Option<&str>) {
        let parsed = mode.and_then(ApprovalMode::parse);
        self.policy.set_session_mode(parsed);
        self.mode_changed = true;
        if let Log::Store { store, session: Some(id), .. } = &self.log
            && let Err(error) = store.set_approval_mode(id, parsed.map(ApprovalMode::name))
        {
            log::warn!("can't keep the session's approval mode: {error:#}");
        }
        if !self.headless
            && let Some(desk) = &self.desk
        {
            desk.mode_changed(mode);
        }
    }

    fn set_wake(&mut self, wake: bool) {
        if let Some(flock) = &self.flock {
            flock.set_wake(wake);
        }
    }

    /// Tell peers what this agent is doing and on which model.
    fn flock_presence(&self) {
        let Some(flock) = &self.flock else { return };
        let presence = match self.status {
            None | Some(Status::Starting) => Presence::Starting,
            Some(Status::Working) => Presence::Working,
            Some(Status::NeedsYou) => Presence::Approval,
            Some(_) => Presence::Idle,
        };
        let model = self.model.as_ref().map(model_id);
        flock.set_presence(presence, model.as_deref());
    }

    // ===== plumbing =====

    /// The next inbox message. `None` once `deadline` passed, or when a
    /// subagent sees its parent's abort (then `self.abort` is set).
    fn next(&mut self, deadline: Option<Instant>) -> Option<Inbox> {
        loop {
            if self.ended_from_above() {
                self.abort.abort();
                self.children_abort.abort();
            }
            let now = Instant::now();
            let refresh_at = self.refresh_due();
            if refresh_at.is_some_and(|at| at <= now) {
                // A quiet conversation's prompt has had its refreshes: it is
                // let go, and the idle loop decides how ([`Self::lapse`]).
                if self.kept_warm.take_if(|kept| kept.idle && kept.refreshes >= IDLE_REFRESHES).is_some() {
                    return Some(Inbox::Lapsing);
                }
                self.refresh_cache();
                continue;
            }
            let until_refresh = refresh_at.map(|at| at - now);
            let wait = match deadline {
                Some(deadline) => deadline.checked_duration_since(now).filter(|wait| !wait.is_zero())?,
                None if self.external_abort.is_none() => match until_refresh {
                    Some(until) => until,
                    // Nothing to keep warm: the next message, however long it takes.
                    None => return self.inbox.recv().ok(),
                },
                None => ABORT_POLL,
            };
            let wait = if self.external_abort.is_some() { wait.min(ABORT_POLL) } else { wait };
            let wait = until_refresh.map_or(wait, |until| wait.min(until));
            match self.inbox.recv_timeout(wait) {
                Ok(message) => return Some(message),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if self.ended_from_above() {
                        self.abort.abort();
                        self.children_abort.abort();
                        return None;
                    }
                    // A subagent without a deadline looks at its parent's
                    // abort between polls; the lead was only woken to
                    // refresh the cache and goes on waiting.
                    if deadline.is_none() && self.external_abort.is_some() {
                        return None;
                    }
                },
                Err(mpsc::RecvTimeoutError::Disconnected) => return None,
            }
        }
    }

    /// When the kept prompt needs its next refresh, while one is kept.
    /// Between turns that is while agents this one started run and their
    /// results wake it (without them nobody asks again before the user
    /// does), and for the user's next message [`IDLE_REFRESHES`] times: one
    /// period after the last of those it is due once more, to be let go
    /// ([`Inbox::Lapsing`]).
    fn refresh_due(&self) -> Option<Instant> {
        let kept = self.kept_warm.as_ref()?;
        let awaited = |flock: &Arc<Member>| flock.wakes() && flock.running_descendants() > 0;
        if self.held.is_some() && !self.flock.as_ref().is_some_and(awaited) {
            return None;
        }
        (kept.idle || kept.refreshes < KEEP_WARM_REFRESHES).then(|| kept.due(self.shared.hooks.keep_warm_after))
    }

    /// Send the kept request again and cut the reply off as it begins.
    /// Reading a cached prompt restarts the time the provider keeps it
    /// (five minutes), so a turn that waits longer than that (a slow
    /// answer, a long command, agents at work) doesn't pay to write its
    /// whole conversation into the cache again with the next request, nor
    /// does the user's next message to a conversation left alone a while.
    fn refresh_cache(&mut self) {
        let Some(kept) = &mut self.kept_warm else { return };
        kept.touched = Instant::now();
        kept.refreshes += 1;
        // Told to hold back: a refresh is a request too.
        if self.shared.held_for(&kept.model, &kept.auth).is_some() {
            return;
        }
        (self.shared.hooks.refreshing)(&kept.context, kept.idle);
        let (providers, tx) = (self.shared.providers.clone(), self.tx.clone());
        let (model, context, auth) = (kept.model.clone(), kept.context.clone(), kept.auth.clone());
        let options = StreamOptions { abort: AbortSignal::default(), ..kept.options.clone() };
        let spawned = thread::Builder::new().name(REFRESH_THREAD.into()).spawn(move || {
            let Some(provider) = providers.get(model.api) else { return };
            let stop = options.abort.clone();
            let mut began = false;
            provider.stream(&model, &context, &options, &auth, &mut |event| match event {
                StreamEvent::Done(mut message) => {
                    // Cut off before the provider counted it: the prompt it
                    // read (from the cache, which is the point) is estimated.
                    let usage = &mut message.usage;
                    if began && usage.input + usage.cache_read + usage.cache_write == 0 {
                        usage.cache_read = request_tokens(&context);
                        usage.estimated = true;
                        usage.cost = Default::default();
                        price(&model, usage);
                    }
                    let _ = tx.send(Inbox::Refreshed(Box::new(message)));
                    ControlFlow::Break(())
                },
                // The prompt has been read: nothing of the answer is wanted.
                _ => {
                    began = true;
                    stop.abort();
                    ControlFlow::Continue(())
                },
            });
        });
        if let Err(error) = spawned {
            log::warn!("can't start the cache refresh: {error}");
        }
    }

    fn auth(&self, model: &Model) -> Result<ResolvedAuth, String> {
        match self.shared.creds.resolve(&model.provider) {
            Ok(Some(auth)) => Ok(auth),
            Ok(None) => Err(format!("No credential for {}: sign in or add an API key.", model.provider)),
            Err(error) => Err(format!("Can't load the credential for {}: {error:#}", model.provider)),
        }
    }

    fn add_user(&mut self, text: String) {
        self.add_user_input(UserInput::text(text));
    }

    /// Save a user message (its attachments read in) and show it.
    fn add_user_input(&mut self, input: UserInput) {
        self.add_user_input_with(input, None);
    }

    /// [`Self::add_user_input`], the message opening with `digest` (the
    /// project's, [`crate::prompt::digest`]): the model reads it, the chat
    /// and the session's history show the user's text alone.
    fn add_user_input_with(&mut self, input: UserInput, digest: Option<String>) {
        let mut content = user_content(&input.text, &input.attachments);
        if let Some(digest) = digest {
            content.insert(0, Content::Text { text: digest, text_signature: None });
        }
        let message = UserMessage { content, timestamp: now_ms() };
        self.persist(EntryBody::Message { message: Message::User(message) });
        let id = self.item_id("u");
        (self.emit)(Event::ItemAdded(Item::User { id: id.clone(), text: input.text.clone(), attachments: input.attachments }));
        // A lead's first turn can last the whole task: the title comes now.
        self.request_title();
        self.review_asked |= policy::asks_for_review(&input.text);
        // A helper's assignment is its lead's text, not the user asking.
        if self.child.is_none()
            && let Some(auto) = &mut self.auto
        {
            auto.user(&input.text);
        }
        self.learn_from_user(&input.text, id);
    }

    /// An image in the chat.
    fn show_image(&mut self, image: ShownImage) {
        let id = self.item_id("img");
        (self.emit)(Event::ItemAdded(Item::Image {
            id,
            path: image.path,
            caption: image.caption,
            width: image.width,
            height: image.height,
            source: image.source,
        }));
    }

    /// Save an entry; the session itself is created with its first entry
    /// (model and thinking level first).
    fn persist(&mut self, body: EntryBody) {
        if let Log::Store { store, cwd, session } = &mut self.log
            && session.is_none()
        {
            match store.create(cwd) {
                Ok(info) => {
                    let id = info.id;
                    let head = self
                        .model
                        .iter()
                        .map(|model| EntryBody::ModelChange { model: model_id(model).to_string() })
                        .chain([EntryBody::ThinkingLevelChange { level: self.effort }])
                        .chain(self.auto.as_ref().map(|_| auto_effort::on_entry(self.effort)));
                    for entry in head {
                        if let Err(error) = store.append(&id, entry) {
                            log::warn!("can't save the session head: {error:#}");
                        }
                    }
                    // The flow it runs, as it runs: a resumed chat runs this.
                    let flow = self.shared.session_flow();
                    if let Err(error) = store.set_session_flow(&id, &flow.compiled.flow, flow.chosen_by) {
                        log::warn!("can't keep the session's Flock flow: {error:#}");
                    }
                    // And on the mode it was given before it was saved.
                    if let Some(mode) = self.policy.session_mode()
                        && let Err(error) = store.set_approval_mode(&id, Some(mode.name()))
                    {
                        log::warn!("can't keep the session's approval mode: {error:#}");
                    }
                    if let Some(flock) = &self.flock {
                        flock.set_session(&id);
                    }
                    self.owned = owner::own(&self.shared.agent_dir, &id).ok();
                    (self.emit)(Event::SessionId(id.to_string().into()));
                    *session = Some(id);
                },
                Err(error) => {
                    let text = format!("Can't save the session: {error:#}");
                    self.notice(NoticeLevel::Error, text);
                    return;
                },
            }
        }
        let result = match &mut self.log {
            Log::Store { store, session: Some(id), .. } => store.append(id, body).map(drop),
            Log::Store { session: None, .. } => Ok(()),
            Log::Memory { entries } => {
                let entry = Entry {
                    id: uuid::Uuid::now_v7().to_string().into(),
                    parent_id: entries.last().map(|last| last.id.clone()),
                    seq: entries.len() as i64,
                    created_at: now_ms(),
                    body,
                };
                // Kept on the bus too, so it can be revived after a restart.
                if let Some(flock) = &self.flock {
                    flock.save_entry(&entry);
                }
                entries.push(entry);
                Ok(())
            },
        };
        if let Err(error) = result {
            self.notice(NoticeLevel::Error, format!("Can't save the session: {error:#}"));
        }
    }

    /// Price the message (unless the provider did), add it to the totals and
    /// report usage.
    fn account(&mut self, model: &Model, message: &mut AssistantMessage) {
        self.priced_and_added(model, message);
        // A request that never reached the model (no connection) measured
        // nothing and cost nothing: the context and the cache are as the
        // last answer left them.
        if usage_tokens(&message.usage) == 0 {
            return;
        }
        let usage = &message.usage;
        let settings = self.shared.live_settings().compaction;
        let prompt = usage.input + usage.cache_read + usage.cache_write;
        // What the request before this one sent, the provider's cache could serve.
        let sent_to = (model_id(model), self.sent_with);
        let held = match &self.cached {
            Some((id, effort, held)) if (id, effort) == (&sent_to.0, &sent_to.1) => *held,
            _ => 0,
        };
        self.carried += carry_cost(usage, held, condensed_tokens(self.fixed_tokens(), &settings), model);
        self.cached = Some((sent_to.0, sent_to.1, prompt));
        self.emit_usage(Some(usage_tokens(&message.usage)));
    }

    /// [`Self::account`] for a reply that is not part of the conversation
    /// (a compaction's notes, a retried attempt): its size says nothing
    /// about the context. Saved as a message never, its cost is kept aside
    /// in the store (a Flock agent's, for its lead's task), where Settings ›
    /// Spending reads it.
    fn account_aside(&mut self, model: &Model, message: &mut AssistantMessage) {
        self.priced_and_added(model, message);
        if usage_tokens(&message.usage) == 0 {
            return;
        }
        match &self.log {
            Log::Store { store, session: Some(id), .. } => {
                if let Err(error) = store.record_aside(Some(id), "aside", message) {
                    log::warn!("can't keep what session {id}'s reply cost: {error:#}");
                }
            },
            Log::Store { session: None, .. } => {},
            Log::Memory { .. } => {
                if let Some(flock) = &self.flock {
                    flock.record_aside(message);
                }
            },
        }
    }

    /// Price the message (unless the provider did) and add it to the totals.
    fn priced_and_added(&mut self, model: &Model, message: &mut AssistantMessage) {
        let usage = &mut message.usage;
        if usage.cost.total == 0.0 && usage_tokens(usage) > 0 {
            price(model, usage);
        }
        let usage = usage.clone();
        self.usage_add(&usage);
    }

    /// The options of the conversation's requests. Notes asked for in
    /// place use the same ones (with a `max_tokens`), so the provider's
    /// cache serves them.
    fn request_options(&self, max_tokens: Option<u32>) -> StreamOptions {
        StreamOptions {
            max_tokens,
            effort: self.thinking(),
            cache: cache_retention(),
            session_id: Some(self.log.session().map_or_else(|| self.cache_key.clone(), |id| id.to_string())),
            temperature: None,
            abort: self.abort.clone(),
        }
    }

    fn usage_add(&mut self, usage: &Usage) {
        let total = &mut self.usage;
        total.input += usage.input;
        total.output += usage.output;
        total.cache_read += usage.cache_read;
        total.cache_write += usage.cache_write;
        total.cache_write_1h += usage.cache_write_1h;
        total.estimated |= usage.estimated;
        if let Some(reasoning) = usage.reasoning {
            *total.reasoning.get_or_insert(0) += reasoning;
        }
        total.cost.input += usage.cost.input;
        total.cost.output += usage.cost.output;
        total.cost.cache_read += usage.cost.cache_read;
        total.cost.cache_write += usage.cost.cache_write;
        total.cost.total += usage.cost.total;
    }

    /// Report the totals and the context: `context_tokens` as measured
    /// (else estimated from the conversation), the window, what fills it
    /// and where compaction triggers.
    fn emit_usage(&mut self, context_tokens: Option<u64>) {
        // What it spent since it last reported goes to its Flock flow run
        // (none: spent outside a run, charged to none).
        let delta = self.usage.cost.total - self.charged;
        if delta > 0.0 {
            self.charged = self.usage.cost.total;
            if let Some(run) = &self.flow_run {
                // Saved with the chat from the lead's first spend on (a
                // worker's transcript is no chat), so what it spent is kept
                // should dove close before it ends.
                if self.child.is_none() {
                    self.bind_run_session(run);
                }
                run.charge(self.node.as_ref(), delta);
            }
        }
        // And its tokens to its step (the replay's "18.2K in · 2.4K out").
        let counted = (self.usage.input + self.usage.cache_read + self.usage.cache_write, self.usage.output);
        if counted != self.tokens_counted
            && let (Some(run), Some(node)) = (&self.flow_run, &self.node)
        {
            run.count_tokens(node, counted.0.saturating_sub(self.tokens_counted.0), counted.1.saturating_sub(self.tokens_counted.1));
            self.tokens_counted = counted;
        }
        let messages = self.log.context().map(|context| context.messages).unwrap_or_default();
        let tokens = context_tokens.or_else(|| (!messages.is_empty()).then(|| self.context_tokens(&messages)));
        let window = self.model.as_ref().map(|model| u64::from(model.context_window)).filter(|window| *window > 0);
        let settings = self.shared.live_settings().compaction;
        let compact_at = match (&self.model, window) {
            (Some(model), Some(window)) if settings.enabled => {
                Some(compaction_trigger(model.context_window, &settings) as f32 / window as f32)
            },
            _ => None,
        };
        let breakdown = tokens.map(|tokens| self.context_breakdown(&messages, tokens));
        let total = &self.usage;
        (self.emit)(Event::Usage(UiUsage {
            input_tokens: total.input,
            output_tokens: total.output,
            cache_read_tokens: total.cache_read,
            cost_usd: Some(total.cost.total),
            context_used: tokens.zip(window).map(|(tokens, window)| (tokens as f32 / window as f32).min(1.0)),
            context_tokens: tokens,
            context_window: window,
            context_breakdown: breakdown,
            compact_at,
        }));
    }

    /// `tokens` split into the system prompt with the tool definitions, the
    /// files (`read`/`search` results, and `grep`'s in older sessions) and
    /// the rest of the conversation, in proportion to their estimated sizes.
    fn context_breakdown(&self, messages: &[Message], tokens: u64) -> ContextBreakdown {
        let system = self.fixed_tokens();
        let (mut files, mut conversation) = (0u64, 0u64);
        for message in messages {
            match message {
                Message::ToolResult(result) if matches!(result.tool_name.as_str(), "read" | "search" | "grep") => {
                    files += estimate_tokens(message)
                },
                _ => conversation += estimate_tokens(message),
            }
        }
        let estimated = system + files + conversation;
        if estimated == 0 {
            return ContextBreakdown { system: 0, conversation: tokens, files: 0 };
        }
        let share = |part: u64| (part as f64 / estimated as f64 * tokens as f64).round() as u64;
        let (system, files) = (share(system), share(files));
        ContextBreakdown { system, files, conversation: tokens.saturating_sub(system + files) }
    }

    /// The estimated size of what every request starts with: the system
    /// prompt and the tool definitions.
    fn fixed_tokens(&self) -> u64 {
        let specs: Vec<ToolSpec> = self.tools.iter().map(|tool| tool.spec()).collect();
        fixed_estimate(&self.system, specs.iter())
    }

    /// Call ids stay unique across the conversation (`ensureUniqueToolCallIds`).
    fn unique_ids(&mut self, message: &mut AssistantMessage) {
        for content in &mut message.content {
            if let Content::ToolCall { id, .. } = content {
                if self.call_ids.contains(id.as_str()) {
                    let mut n = 2;
                    while self.call_ids.contains(&format!("{id}_{n}")) {
                        n += 1;
                    }
                    *id = format!("{id}_{n}");
                }
                self.call_ids.insert(id.clone());
            }
        }
    }

    /// The tool a call really runs and its arguments: a gateway's target
    /// (`mcp_call` → `mcp__server_tool`), else the call itself.
    fn effective_call(&self, name: &str, args: &Json) -> (String, Json) {
        self.find_tool(name)
            .and_then(|tool| tool.delegate(args))
            .unwrap_or_else(|| (name.to_owned(), args.clone()))
    }

    /// The transcript item of a call, titled after the tool it really runs.
    fn tool_item(&mut self, name: &str, args: &Json) -> ToolCall {
        let card = self.find_tool(name).and_then(|tool| tool.card(args));
        let (name, args) = self.effective_call(name, args);
        let (name, args) = (name.as_str(), &args);
        ToolCall {
            id: self.item_id("tool"),
            kind: tool_kind(name, args),
            title: tool_title(name, args, None),
            status: ToolStatus::Pending,
            output: String::new(),
            locations: arg_locations(&self.cwd, name, args),
            diff: None,
            duration: None,
            card,
            input: (!args.is_null()).then(|| args.clone()),
            exit: None,
        }
    }

    fn item_id(&mut self, kind: &str) -> ItemId {
        self.items += 1;
        match self.revival {
            0 => format!("dove-{kind}-{}", self.items).into(),
            run => format!("dove-{kind}-{run}.{}", self.items).into(),
        }
    }

    fn notice(&mut self, level: NoticeLevel, text: String) {
        let id = self.item_id("notice");
        (self.emit)(Event::ItemAdded(Item::Notice { id, level, text }));
    }

    /// [`Self::notice`], kept in the transcript too: a reopened chat shows
    /// it in its place ([`NOTICE_ENTRY`]).
    fn saved_notice(&mut self, level: NoticeLevel, text: String) {
        self.persist(EntryBody::Custom { custom_type: NOTICE_ENTRY.into(), data: saved_notice_data(level, &text) });
        self.notice(level, text);
    }

    /// Hold for the agents this one started (`Some`: the status to report
    /// once they are done) or stop holding. dove hears of the change
    /// ([`Event::Held`]): a held agent's turn is over, so it takes the
    /// user's next message at once though its status stays `Working`.
    fn set_held(&mut self, held: Option<Status>) {
        if held.is_some() != self.held.is_some() {
            (self.emit)(Event::Held(held.is_some()));
        }
        self.held = held;
    }

    fn set_status(&mut self, status: Status) {
        if self.status.as_ref() != Some(&status) {
            self.status = Some(status.clone());
            // Peers see the change no later than the UI does.
            self.flock_presence();
            (self.emit)(Event::Status(status));
        }
    }
}

/// How many reminders a subagent gets to end its turn with `yield`.
const MAX_YIELD_REMINDERS: u32 = 3;
/// How often one step samples again a reply the thinking-loop guard (or the
/// server) cut short as a loop: at most three attempts in all, this one
/// plus two.
const MAX_LOOP_RESAMPLES: u32 = 2;

/// The result of calls a queued user message skipped (the steer arrived
/// before they started).
pub(crate) const SKIPPED: &str = "Not run: a message from the user arrived mid-step and takes priority, so this \
                                  call was skipped and left the files as they were.";

/// Why a call has no real result.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Unran<'a> {
    /// The reply hit the output limit (`max_tokens`, when known) before the
    /// call's arguments were complete.
    Cut(Option<u32>),
    /// The provider's stream failed; its error.
    Failed(&'a str),
    /// The user stopped the step; `running`: the call had started.
    Stopped { running: bool },
    /// The user stopped the step at a guard.
    Guard,
    /// dove closed while the call ran (found when the session reopens, or
    /// as the session closes under it).
    Closed,
}

/// The failed result written for a call that [`Unran`].
pub(crate) fn unran_text(why: Unran) -> String {
    match why {
        Unran::Cut(limit) => {
            let limit = limit.map(|tokens| format!(" of {tokens} tokens")).unwrap_or_default();
            format!(
                "Not run: your reply reached its output limit{limit} before this call's arguments were complete, so \
                 dove dropped the call and nothing happened. Make the call again with arguments well inside that \
                 limit, such as a targeted `edit` rather than a whole-file rewrite."
            )
        },
        Unran::Failed(error) => {
            format!(
                "Not run: the provider's stream failed before this call could run, so nothing happened. The error: \
                 {error}"
            )
        },
        Unran::Stopped { running: false } => {
            "Not run: the user stopped this step before the call started, so it had no effect.".into()
        },
        Unran::Stopped { running: true } => "Interrupted: the user stopped this step while the call was running. It may \
                                             have done part of its work (a file partly written, a command partly run): \
                                             check the state before you rely on it or run it again."
            .into(),
        Unran::Guard => "Not run: the user stopped this step at a guard pause.".into(),
        Unran::Closed => "Interrupted: dove closed while this call was running. It may have done part of its work (a \
                          file partly written, a command partly run): check the state before you rely on it or run it \
                          again."
            .into(),
    }
}

/// Stream `context` on a thread of its own, pushing events into the inbox
/// tagged with `request`. Always delivers exactly one `Done`.
pub(crate) fn spawn_stream(
    providers: Arc<Providers>,
    model: Model,
    context: Arc<Context>,
    options: StreamOptions,
    auth: ResolvedAuth,
    tx: mpsc::Sender<Inbox>,
    request: u64,
) {
    let fallback = tx.clone();
    let failure = failed_message(&model, StopReason::Error, "can't start the stream thread");
    let spawned = thread::Builder::new().name("dove-agent-stream".into()).spawn(move || {
        let mut done = false;
        let result = catch_unwind(AssertUnwindSafe(|| {
            let Some(provider) = providers.get(model.api) else { return false };
            provider.stream(&model, &context, &options, &auth, &mut |event| {
                done |= matches!(event, StreamEvent::Done(_));
                if tx.send(Inbox::Stream(request, event)).is_err() || options.abort.is_aborted() {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            });
            true
        }));
        if !done {
            let error = match result {
                Ok(false) => format!("No provider speaks {:?}.", model.api),
                Ok(true) => "The provider stream ended without a result.".to_owned(),
                Err(_) => "The provider crashed.".to_owned(),
            };
            let stop = if options.abort.is_aborted() { StopReason::Aborted } else { StopReason::Error };
            let _ = tx.send(Inbox::Stream(request, StreamEvent::Done(failed_message(&model, stop, &error))));
        }
    });
    if spawned.is_err() {
        let _ = fallback.send(Inbox::Stream(request, StreamEvent::Done(failure)));
    }
}

/// The system prompt for `tools` (and the `on_demand` ones behind `tool`)
/// in `cwd`; an isolated agent follows the rules files of `main`, its
/// directory in the lead's tree. An agent that
/// leads (the session's own, or a Flock flow's Team lead, `leads`) also gets
/// the lead block: the orchestration guidance, with which model each role
/// runs on, anchored on its own `model`, and finishing for the user; a plain
/// subagent's framing is its role block. `node`: its flow node. Also returns
/// the skills left out and why, for the session's notices.
#[allow(clippy::too_many_arguments)]
pub(crate) fn system_prompt(
    shared: &Shared,
    cwd: &Path,
    main: Option<&Path>,
    tools: &[Arc<dyn Tool>],
    on_demand: Vec<ToolSpec>,
    subagent: bool,
    model: Option<&Model>,
    mcp: Option<&McpSnapshot>,
    node: Option<&NodePath>,
    leads: bool,
) -> (Vec<String>, Vec<String>) {
    let home = home_dir().unwrap_or_default();
    let tools: Vec<ToolSpec> = tools.iter().map(|tool| tool.spec()).collect();
    let flow = shared.flow();
    let spawns = tools.iter().any(|tool| tool.name == "task");
    let lead = !subagent || leads;
    // The built-in flow: the routing decides; a user's flow: whether its
    // children let their parent pick their model.
    let pick_models = lead
        && spawns
        && if flow.is_builtin() {
            shared.settings.routing == Routing::Mixed
        } else {
            flow.children_of(node).iter().any(|child| child.parent_picks_model)
        };
    let roles = if pick_models {
        ROLES
            .iter()
            .filter_map(|(role, _)| {
                let (found, _) = shared.resolve_model_for(&format!("@{role}"), model)?;
                Some(((*role).to_owned(), model_id(&found).to_string()))
            })
            .collect()
    } else {
        Vec::new()
    };
    let inputs = PromptInputs {
        tools,
        on_demand,
        mcp_instructions: mcp.map(|mcp| mcp.instructions.clone()).unwrap_or_default(),
        mcp_tools: mcp.and_then(|mcp| mcp.block.clone()),
        pick_models,
        roles,
        leads: lead,
        flow: !flow.is_builtin(),
        max_agents: (!flow.is_builtin()).then_some(flow.limits.max_agents),
        ..PromptInputs::discover(cwd, main, &home, &shared.agent_dir)
    };
    (build_system_prompt(&inputs), inputs.skill_warnings)
}

fn failed_message(model: &Model, stop_reason: StopReason, error: &str) -> AssistantMessage {
    AssistantMessage {
        content: Vec::new(),
        api: model.api,
        provider: model.provider.clone(),
        model: model.id.clone(),
        usage: Usage::default(),
        stop_reason,
        error_message: Some(error.to_owned()),
        response_id: None,
        timestamp: now_ms(),
    }
}

fn tool_calls(message: &AssistantMessage) -> Vec<(String, String, Json)> {
    message
        .content
        .iter()
        .filter_map(|content| match content {
            Content::ToolCall { id, name, arguments, .. } => Some((id.clone(), name.clone(), arguments.clone())),
            _ => None,
        })
        .collect()
}

/// A call a turn cut off left running: its id, its tool's name as called,
/// and the tool it ran (a `tool` call's, the one it named) for the notice.
#[derive(Debug, PartialEq)]
struct UnfinishedCall {
    id: String,
    name: String,
    shown: String,
}

/// The calls of the branch's last assistant message that have no result
/// on the branch: what a turn cut off left running. None when a prompt
/// came after it, or when the turn failed.
fn unfinished_calls(branch: &[Entry]) -> Vec<UnfinishedCall> {
    let Some(at) = branch
        .iter()
        .rposition(|entry| matches!(entry.body, EntryBody::Message { message: Message::Assistant(_) }))
    else {
        return Vec::new();
    };
    let EntryBody::Message { message: Message::Assistant(reply) } = &branch[at].body else { return Vec::new() };
    let prompted = branch[at..].iter().any(|entry| matches!(entry.body, EntryBody::Message { message: Message::User(_) }));
    if prompted || matches!(reply.stop_reason, StopReason::Error | StopReason::Aborted) {
        return Vec::new();
    }
    let answered: HashSet<&str> = branch[at..]
        .iter()
        .filter_map(|entry| match &entry.body {
            EntryBody::Message { message: Message::ToolResult(result) } => Some(result.tool_call_id.as_str()),
            _ => None,
        })
        .collect();
    tool_calls(reply)
        .into_iter()
        .filter(|(id, ..)| !answered.contains(id.as_str()))
        .map(|(id, name, arguments)| {
            let shown = gateway_call(&name, &arguments).map_or_else(|| name.clone(), |(target, _)| target.to_owned());
            UnfinishedCall { id, name, shown }
        })
        .collect()
}

/// The ids of `message`'s tool calls, in order.
fn call_ids(message: &AssistantMessage) -> Vec<String> {
    message
        .content
        .iter()
        .filter_map(|content| match content {
            Content::ToolCall { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect()
}

/// The highest effort `model` accepts at or below `wanted` (else its
/// lowest); `None` when it has no reasoning control.
pub(crate) fn clamp_effort(model: &Model, wanted: Option<Effort>) -> Option<Effort> {
    let wanted = wanted?;
    let spec = model.thinking.as_ref()?;
    if spec.efforts.is_empty() {
        return Some(wanted);
    }
    spec.efforts.iter().copied().filter(|effort| *effort <= wanted).max().or_else(|| spec.efforts.iter().copied().min())
}

pub(crate) fn effort_name(effort: Effort) -> String {
    serde_json::to_value(effort).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default()
}

/// `provider/id`, what `SetModel` takes.
pub(crate) fn model_id(model: &Model) -> Arc<str> {
    format!("{}/{}", model.provider, model.id).into()
}

fn usage_tokens(usage: &Usage) -> u64 {
    usage.input + usage.cache_read + usage.cache_write + usage.output
}

/// The estimated tokens of what every request starts with: the system
/// prompt and each tool's name, description and parameter schema
/// (characters / 4, rounded up).
pub(crate) fn fixed_estimate<'a>(system: &[String], tools: impl Iterator<Item = &'a ToolSpec>) -> u64 {
    let chars = system.iter().map(String::len).sum::<usize>()
        + tools.map(|tool| tool.name.len() + tool.description.len() + tool.parameters.to_string().len()).sum::<usize>();
    (chars as u64).div_ceil(4)
}

/// About how many prompt tokens `context` is (the fixed part and the
/// context estimate for the messages): what a request is held against a
/// flow's budget at.
pub(crate) fn request_tokens(context: &Context) -> u64 {
    fixed_estimate(&context.system, context.tools.iter()) + context.messages.iter().map(estimate_tokens).sum::<u64>()
}

/// `DOVE_CACHE_RETENTION`, else the provider default.
fn cache_retention() -> CacheRetention {
    match std::env::var("DOVE_CACHE_RETENTION").as_deref() {
        Ok("none") => CacheRetention::None,
        Ok("long") => CacheRetention::Long,
        _ => CacheRetention::Short,
    }
}

/// The marker before an attached image's block, and a file's mention.
const ATTACHED_IMAGE: &str = "[Attached image: ";
const ATTACHED_FILE: &str = "[Attached file: ";
const ATTACHMENT_FAILED: &str = "[Attachment unreadable: ";

/// A user message's blocks: the text, then each attachment, an image as
/// its marker and image block (a path mention when unreadable), a file as
/// a path mention the model can `read`.
pub(crate) fn user_content(text: &str, attachments: &[Attachment]) -> Vec<Content> {
    let block = |text: String| Content::Text { text, text_signature: None };
    let mut content = Vec::new();
    if !text.is_empty() || attachments.is_empty() {
        content.push(block(text.to_owned()));
    }
    for attachment in attachments {
        let path = attachment.path.display();
        if !attachment.is_image() {
            content.push(block(format!("{ATTACHED_FILE}{path}]")));
            continue;
        }
        content.push(block(format!("{ATTACHED_IMAGE}{path}]")));
        if crate::privacy::blocked(std::path::Path::new(""), &attachment.path, false) {
            content.push(block(format!("{ATTACHMENT_FAILED}it matches \"Never send these files\" in Settings]")));
            continue;
        }
        match load_image(&attachment.path) {
            Ok(image) => content.push(image.content()),
            Err(error) => content.push(block(format!("{ATTACHMENT_FAILED}{error}]"))),
        }
    }
    content
}

/// The text and attachments [`user_content`] was built from.
pub(crate) fn split_user_content(content: &[Content]) -> (String, Vec<Attachment>) {
    let mut texts = Vec::new();
    let mut attachments = Vec::new();
    for block in content {
        let Content::Text { text, .. } = block else { continue };
        let marked = |prefix: &str| text.strip_prefix(prefix).and_then(|rest| rest.strip_suffix(']'));
        if let Some(path) = marked(ATTACHED_IMAGE).or_else(|| marked(ATTACHED_FILE)) {
            attachments.push(Attachment::from_path(path));
        } else if marked(ATTACHMENT_FAILED).is_none() && !crate::prompt::digest::is_digest(text) {
            texts.push(text.as_str());
        }
    }
    (texts.join("\n"), attachments)
}

/// A message for the Flock bus, which carries text: `text`, then a line
/// per attachment with the markers a user message has ([`user_content`]),
/// the path the agent opens with `read` (which shows it images too).
pub(crate) fn bus_body(text: &str, attachments: &[Attachment]) -> String {
    let mut body = text.trim_end().to_owned();
    for attachment in attachments {
        if !body.is_empty() {
            body.push('\n');
        }
        let marker = if attachment.is_image() { ATTACHED_IMAGE } else { ATTACHED_FILE };
        body.push_str(&format!("{marker}{}]", attachment.path.display()));
    }
    body
}

/// `custom_type` of the entry that records an image shown in the chat.
const SHOWN_IMAGE_ENTRY: &str = "dove_image";
/// `custom_type` of the entry that records a call's card: `{ call, card }`.
const TOOL_CARD_ENTRY: &str = "dove_tool_card";
/// `custom_type` of the debug record of a call whose broken JSON arguments
/// were repaired before it ran: `{ call, tool, fixes }`.
const ARGS_REPAIRED_ENTRY: &str = "dove_args_repaired";
/// `custom_type` of the message that reminds the agent of open plan items
/// when it ends its turn: the model reads it, the chat doesn't show it.
const PLAN_REMINDER: &str = "dove_plan_reminder";

/// `custom_type` of a chat note kept with the transcript, which a reopened
/// chat shows again (Default team's review notes): `{ level, text }`. The
/// model doesn't read it.
const NOTICE_ENTRY: &str = "dove_notice";

/// [`NOTICE_ENTRY`]'s data.
fn saved_notice_data(level: NoticeLevel, text: &str) -> Json {
    let level = match level {
        NoticeLevel::Info => "info",
        NoticeLevel::Warning => "warning",
        NoticeLevel::Error => "error",
    };
    serde_json::json!({ "level": level, "text": text })
}

/// [`saved_notice_data`] read back.
fn saved_notice_of(data: &Json) -> Option<(NoticeLevel, String)> {
    let level = match data.get("level")?.as_str()? {
        "warning" => NoticeLevel::Warning,
        "error" => NoticeLevel::Error,
        _ => NoticeLevel::Info,
    };
    Some((level, data.get("text")?.as_str()?.to_owned()))
}

/// A reopened call's card: the one it saved, else for an `edit` call what
/// its arguments change (older calls included, shown only).
fn card_of(saved: &HashMap<&str, ToolCard>, call_id: &str, name: &str, arguments: &Json) -> Option<ToolCard> {
    saved.get(call_id).cloned().or_else(|| if name == edit::NAME { edit::card_from_args(arguments) } else { None })
}

/// The saved cards of `entries`' calls, by call id.
fn saved_cards(entries: &[Entry]) -> HashMap<&str, ToolCard> {
    entries
        .iter()
        .filter_map(|entry| match &entry.body {
            EntryBody::Custom { custom_type, data } if custom_type == TOOL_CARD_ENTRY => {
                let call = data.get("call")?.as_str()?;
                let card = serde_json::from_value(data.get("card")?.clone()).ok()?;
                Some((call, card))
            },
            _ => None,
        })
        .collect()
}

fn shown_image_json(image: &ShownImage) -> Json {
    let source = match image.source {
        ImageSource::Screenshot => "screenshot",
        ImageSource::File => "file",
        ImageSource::Generated => "generated",
    };
    serde_json::json!({
        "path": image.path.to_string_lossy(),
        "caption": image.caption,
        "width": image.width,
        "height": image.height,
        "source": source,
    })
}

fn shown_image_from_json(data: &Json) -> Option<ShownImage> {
    let source = match data.get("source")?.as_str()? {
        "screenshot" => ImageSource::Screenshot,
        "generated" => ImageSource::Generated,
        _ => ImageSource::File,
    };
    let size = |key: &str| data.get(key).and_then(Json::as_u64).and_then(|value| u32::try_from(value).ok());
    Some(ShownImage {
        path: PathBuf::from(data.get("path")?.as_str()?),
        caption: data.get("caption").and_then(Json::as_str).map(str::to_owned),
        width: size("width")?,
        height: size("height")?,
        source,
    })
}

/// A saved transcript as the items a watcher shows (a finished worker's),
/// each with when its entry was saved (ms since the epoch): user, thinking
/// and assistant items, tool calls with their results, shown images, and a
/// notice where it compacted. Ids are `dove-<kind>-N`. As live: a `write`
/// of several files is an item per file (`<id>-2`…), a file it created
/// carries its diff, and a `yield` shows what it handed in.
pub(crate) fn transcript_items(entries: &[Entry], cwd: &Path) -> Vec<(Item, i64)> {
    let results: HashMap<&str, &ToolResultMessage> = entries
        .iter()
        .filter_map(|entry| match &entry.body {
            EntryBody::Message { message: Message::ToolResult(result) } => Some((result.tool_call_id.as_str(), result)),
            _ => None,
        })
        .collect();
    let cards = saved_cards(entries);
    let mut items = Vec::new();
    let mut n = 0u64;
    let mut id = |kind: &str| -> ItemId {
        n += 1;
        format!("dove-{kind}-{n}").into()
    };
    for entry in entries {
        let at = entry.created_at;
        match &entry.body {
            EntryBody::Message { message: Message::User(user) } => {
                let (text, attachments) = split_user_content(&user.content);
                items.push((Item::User { id: id("u"), text, attachments }, at));
            },
            EntryBody::Message { message: Message::Assistant(message) } => {
                for content in &message.content {
                    match content {
                        Content::Thinking { thinking, .. } if !thinking.is_empty() => {
                            items.push((Item::Thinking { id: id("t"), text: thinking.clone() }, at));
                        },
                        Content::Text { text, .. } if !text.is_empty() => {
                            items.push((Item::Assistant { id: id("a"), text: text.clone() }, at));
                        },
                        Content::ToolCall { id: call_id, name, arguments, .. } => {
                            let (status, output) = match results.get(call_id.as_str()) {
                                Some(result) if result.is_error => (ToolStatus::Failed, tail(text_of(&result.content))),
                                Some(result) => (ToolStatus::Done, tail(text_of(&result.content))),
                                None => (ToolStatus::Failed, String::new()),
                            };
                            let written = if name == crate::tools::write::NAME && status == ToolStatus::Done {
                                written_files(arguments, &output, cwd)
                            } else {
                                Vec::new()
                            };
                            let output = if name == yield_::NAME && status == ToolStatus::Done { yield_::handed_in(arguments) } else { output };
                            let mut written = written.into_iter();
                            // How long it ran: from the message that made it
                            // to its result.
                            let duration = results
                                .get(call_id.as_str())
                                .and_then(|result| u64::try_from(result.timestamp - at).ok())
                                .map(Duration::from_millis);
                            let call = ToolCall {
                                id: id("tool"),
                                kind: tool_kind(name, arguments),
                                title: tool_title(name, arguments, None),
                                status,
                                output,
                                locations: arg_locations(cwd, name, arguments),
                                diff: written.next().and_then(|(_, diff)| diff),
                                duration,
                                card: card_of(&cards, call_id, name, arguments),
                                input: Some(gateway_call(name, arguments).map_or_else(|| arguments.clone(), |(_, args)| args))
                                    .filter(|args| !args.is_null()),
                                exit: None,
                            };
                            let more: Vec<ToolCall> = written
                                .enumerate()
                                .map(|(ix, (path, diff))| {
                                    let file = path.file_name().map_or_else(|| path.display().to_string(), |file| file.to_string_lossy().into_owned());
                                    ToolCall {
                                        id: format!("{}-{}", call.id, ix + 2).into(),
                                        kind: ToolKind::Edit,
                                        title: format!("{} ({file})", call.title),
                                        status,
                                        output: String::new(),
                                        locations: vec![path],
                                        diff,
                                        duration,
                                        card: None,
                                        input: None,
                                        exit: None,
                                    }
                                })
                                .collect();
                            items.push((Item::Tool(call), at));
                            items.extend(more.into_iter().map(|call| (Item::Tool(call), at)));
                        },
                        _ => {},
                    }
                }
            },
            EntryBody::Custom { custom_type, data } if custom_type == NOTICE_ENTRY => {
                if let Some((level, text)) = saved_notice_of(data) {
                    items.push((Item::Notice { id: id("notice"), level, text }, at));
                }
            },
            EntryBody::Custom { custom_type, data } if custom_type == SHOWN_IMAGE_ENTRY => {
                if let Some(image) = shown_image_from_json(data) {
                    let image = Item::Image {
                        id: id("img"),
                        path: image.path,
                        caption: image.caption,
                        width: image.width,
                        height: image.height,
                        source: image.source,
                    };
                    items.push((image, at));
                }
            },
            EntryBody::Compaction { tokens_before, .. } => items.push((
                Item::Notice {
                    id: id("notice"),
                    level: NoticeLevel::Info,
                    text: format!("Compacted the conversation ({tokens_before} tokens)."),
                },
                at,
            )),
            _ => {},
        }
    }
    items
}

/// The files a saved `write` call wrote, in its order, each with its diff
/// when its result says it created it ("Created src/a.rs: 12 lines"): the
/// file was empty before. A file it replaced has no diff (its text before
/// isn't saved); one it didn't write is left out.
fn written_files(arguments: &Json, output: &str, cwd: &Path) -> Vec<(PathBuf, Option<Diff>)> {
    let resolve = |raw: &str| {
        let path = Path::new(raw.trim());
        if path.is_absolute() { path.to_path_buf() } else { cwd.join(path) }
    };
    // "Created <path>: …" / "Replaced <path>: …", by the file's path.
    let said = |verb: &str, path: &Path| {
        output.lines().any(|line| {
            line.strip_prefix(verb).and_then(|rest| rest.split_once(": ")).is_some_and(|(shown, _)| resolve(shown) == path)
        })
    };
    crate::tools::write::entries(arguments)
        .into_iter()
        .filter_map(|entry| {
            let path = resolve(str_arg(entry, "path")?);
            if said("Created ", &path) {
                let content = str_arg(entry, "content").unwrap_or_default();
                let new_text = crate::tools::util::normalize_to_lf(content).into_owned();
                return Some((path.clone(), Some(Diff { path, old_text: None, new_text })));
            }
            said("Replaced ", &path).then_some((path, None))
        })
        .collect()
}

pub(crate) fn text_of(content: &[Content]) -> String {
    let texts: Vec<&str> = content
        .iter()
        .filter_map(|block| match block {
            Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    texts.join("\n")
}

fn render_json(value: &Json) -> String {
    match value {
        Json::String(text) => text.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    }
}

pub(crate) fn error_output(text: String) -> ToolOutput {
    ToolOutput { content: vec![Content::Text { text, text_signature: None }], is_error: true, details: Default::default() }
}

/// `args` with the command line `old` replaced by `new` wherever the call
/// carries it: its own `command`, or one in the arguments it passes on.
fn with_command(args: &Json, old: &str, new: &str) -> Json {
    fn replace(value: &mut Json, old: &str, new: &str) {
        match value {
            Json::Object(map) => {
                for (key, value) in map.iter_mut() {
                    if key == "command" && value.as_str() == Some(old) {
                        *value = Json::String(new.to_owned());
                    } else {
                        replace(value, old, new);
                    }
                }
            },
            Json::Array(items) => items.iter_mut().for_each(|item| replace(item, old, new)),
            _ => {},
        }
    }
    let mut args = args.clone();
    replace(&mut args, old, new);
    args
}

/// The approval dialog's detail: the command for shells, else the
/// arguments (a multi-file write's files named first: one approval covers
/// them all).
fn approval_detail(name: &str, args: &Json) -> Option<String> {
    if let Some(command) = str_arg(args, "command")
        && matches!(name, "bash" | "shell" | "exec")
    {
        return Some(command.to_owned());
    }
    let mut text = serde_json::to_string_pretty(args).ok()?;
    if name == crate::tools::write::NAME && args.get("files").is_some() {
        let paths = crate::tools::write::paths(args);
        text = format!("{} files: {}\n\n{text}", paths.len(), paths.join(", "));
    }
    if text.len() > 4000 {
        let mut cut = 4000;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push('…');
    }
    Some(text)
}

/// Paths a call names, before it runs. Reads and searches must name an
/// existing file (possibly with a `:10-20` selector); edits may create one.
fn arg_locations(cwd: &Path, name: &str, args: &Json) -> Vec<PathBuf> {
    let kind = tool_kind(name, args);
    let resolve = |raw: &str| {
        let path = Path::new(raw);
        if path.is_absolute() { path.to_path_buf() } else { cwd.join(path) }
    };
    // A read of several files names them in `paths`.
    let read = if name == "read" { crate::tools::read::paths_of(args) } else { Vec::new() };
    let raws: Vec<&str> = if name == crate::tools::write::NAME {
        crate::tools::write::paths(args)
    } else if name == "read" {
        read.iter().map(String::as_str).collect()
    } else {
        ["path", "oldPath", "newPath"].iter().filter_map(|key| str_arg(args, key)).collect()
    };
    raws.into_iter()
        .filter(|raw| !is_internal_url(raw))
        .filter_map(|raw| {
            let path = resolve(raw);
            if kind == ToolKind::Edit || path.is_file() {
                return Some(path);
            }
            let (base, selector) = raw.rsplit_once(':')?;
            let selector_ok = !selector.is_empty()
                && selector.chars().all(|c| c.is_ascii_digit() || matches!(c, '-' | '+' | ','));
            let path = resolve(base);
            (selector_ok && path.is_file()).then_some(path)
        })
        .collect()
}

fn tail(mut text: String) -> String {
    if text.len() > OUTPUT_LIMIT {
        let mut cut = text.len() - OUTPUT_LIMIT;
        while !text.is_char_boundary(cut) {
            cut += 1;
        }
        text.drain(..cut);
    }
    text
}

fn push_tail(output: &mut String, text: &str) {
    output.push_str(text);
    if output.len() > OUTPUT_LIMIT {
        *output = tail(std::mem::take(output));
    }
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use core::prelude::v1::test;

    use super::*;

    /// Writes and edits of different files in one step start together;
    /// what comes after them waits until they are done.
    #[test]
    fn changes_to_different_files_run_together_and_nothing_else_with_them() {
        let files = |paths: &[&str]| Concurrency::Files(paths.iter().map(|path| (*path).to_owned()).collect());
        let mut batch =
            Batch { id: 1, calls: Vec::new(), next: 0, running: 0, exclusive: false, writing: Vec::new(), spawner: None, turns: HashMap::new(), why: None };
        assert!(!batch.waits(&files(&["src/a.py"])), "nothing runs");
        batch.running = 1;
        batch.writing.push((0, vec!["src/a.py".into()]));
        assert!(!batch.waits(&files(&["tests/test_a.py"])), "another file");
        assert!(batch.waits(&files(&["./src/A.py"])), "the same file, spelled otherwise");
        assert!(batch.waits(&Concurrency::Shared), "a read or a test run waits for the writes");
        assert!(batch.waits(&Concurrency::Exclusive));
        // A read is running: a write waits for it.
        batch.writing.clear();
        assert!(batch.waits(&files(&["src/a.py"])));
        assert!(!batch.waits(&Concurrency::Shared));
    }

    /// A worker's saved transcript reads as it showed live: a write of
    /// several files is an item per file, a file it created with its diff,
    /// a read of several files names them, and a yield shows what it handed
    /// in. Each item has its entry's time.
    #[test]
    fn a_saved_worker_transcript_reads_as_it_showed_live() {
        let dir = std::env::temp_dir().join(format!("dove-transcript-items-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.h"), "a\n").unwrap();
        let assistant = |calls: Json| {
            serde_json::json!({ "type": "message", "message": {
                "role": "assistant", "content": calls, "api": "anthropic-messages", "provider": "anthropic", "model": "m",
                "usage": { "input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0 }, "stopReason": "toolUse", "timestamp": 0,
            } })
        };
        let result = |id: &str, name: &str, text: &str| {
            serde_json::json!({ "type": "message", "message": {
                "role": "toolResult", "toolCallId": id, "toolName": name, "content": [{ "type": "text", "text": text }], "isError": false, "timestamp": 0,
            } })
        };
        let bodies = [
            assistant(serde_json::json!([{ "type": "toolCall", "id": "r", "name": "read", "arguments": { "paths": [{ "path": "src/a.h" }, { "path": "src/b.h" }] } }])),
            result("r", "read", "== src/a.h =="),
            assistant(serde_json::json!([{ "type": "toolCall", "id": "w", "name": "write", "arguments": { "files": [
                { "path": "src/one.cpp", "content": "1\n2\n" },
                { "path": "src/two.cpp", "content": "3\n" },
                { "path": "src/a.h", "content": "b\n" },
            ] } }])),
            result("w", "write", "Created src/one.cpp: 2 lines · v1\nCreated src/two.cpp: 1 line · v2\nReplaced src/a.h: 1 line (was 1) · v3"),
            assistant(serde_json::json!([{ "type": "toolCall", "id": "y", "name": "yield", "arguments": { "result": "Wrote one and two." } }])),
            result("y", "yield", "Result handed in."),
        ];
        let entries: Vec<Entry> = bodies
            .into_iter()
            .enumerate()
            .map(|(seq, body)| Entry {
                id: format!("e{seq}").into(),
                parent_id: None,
                seq: seq as i64,
                created_at: 1_000 * seq as i64,
                body: serde_json::from_value(body).unwrap(),
            })
            .collect();
        let items = transcript_items(&entries, &dir);
        let _ = std::fs::remove_dir_all(&dir);
        let calls: Vec<(&ToolCall, i64)> = items
            .iter()
            .filter_map(|(item, at)| match item {
                Item::Tool(call) => Some((call, *at)),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), 5, "{calls:#?}");
        let (read, _) = calls[0];
        assert_eq!(read.locations, vec![dir.join("src/a.h")], "the files it read that are there");
        let (one, at) = calls[1];
        assert_eq!(at, 2_000);
        assert_eq!(one.diff.as_ref().map(|diff| (diff.path.clone(), diff.old_text.clone(), diff.new_text.as_str())), Some((dir.join("src/one.cpp"), None, "1\n2\n")));
        let (two, _) = calls[2];
        assert_eq!(two.id, ItemId::from(format!("{}-2", one.id)));
        assert_eq!(two.diff.as_ref().map(|diff| diff.new_text.as_str()), Some("3\n"));
        // A file it replaced: its text before isn't saved, so no diff.
        let (replaced, _) = calls[3];
        assert_eq!((replaced.locations.clone(), replaced.diff.is_none()), (vec![dir.join("src/a.h")], true));
        let (yielded, at) = calls[4];
        assert_eq!((yielded.title.as_str(), yielded.output.as_str(), at), ("yield", "Wrote one and two.", 4_000));
    }

    #[test]
    fn a_safer_command_replaces_the_one_a_tool_call_passes_on() {
        use serde_json::json;

        let direct = json!({ "command": "npm install" });
        assert_eq!(with_command(&direct, "npm install", "npm install --ignore-scripts"), json!({ "command": "npm install --ignore-scripts" }));
        let gateway = json!({ "name": "service", "args": { "op": "start", "command": "npm install && npm run dev" } });
        let safer = with_command(&gateway, "npm install && npm run dev", "npm install --ignore-scripts && npm run dev");
        assert_eq!(safer["args"]["command"], "npm install --ignore-scripts && npm run dev");
        assert_eq!(with_command(&gateway, "something else", "x"), gateway, "only the command asked about");
    }
}
