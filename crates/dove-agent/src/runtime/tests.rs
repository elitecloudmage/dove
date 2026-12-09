//! The engine end to end, against a scripted fake provider, fake tools, an
//! in-memory catalog and a real session store in a temp directory.

use std::{
    ops::ControlFlow,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use dove_agent_model::{
    ApprovalKind, Attachment, Command, CompactionEvent, Event, FlowEvent, ImageSource, Item, NoticeLevel, Session, StartOptions,
    RunOutcome, Status, ToolStatus,
};
use dove_llm::{
    AbortSignal, Api, AssistantMessage, AuthKind, Catalog, Compat, Content, Context, CredentialSource, ErrorClass,
    Json, Message, Model, Pricing, Provider, Providers, ResolvedAuth, StopReason, StreamEvent, StreamOptions, Usage,
};
use serde_json::json;

use super::{Hooks, Overrides, RuntimeDeps, prepare, start_with};
use crate::roles::Routing;
use crate::{
    session::{EntryBody, SessionStore, title::TITLE_PROMPT},
    tools::{Concurrency, Tier, Tool, ToolCx, ToolOutput, ToolTier, plan::PlanTool, task::TaskTool},
};

type Sink<'a> = &'a mut dyn FnMut(StreamEvent) -> ControlFlow<()>;
type Respond = dyn Fn(&Context, &StreamOptions, Sink) + Send + Sync;

/// A provider whose replies a test scripts by looking at the request.
struct FakeProvider {
    respond: Box<Respond>,
    requests: Mutex<Vec<Context>>,
    /// The model each of `requests` went to.
    models: Mutex<Vec<String>>,
    /// The cache refreshes it has answered (the reply's end delivered).
    refreshes_answered: AtomicUsize,
}

impl FakeProvider {
    fn new(respond: Box<Respond>) -> Self {
        Self { respond, requests: Mutex::new(Vec::new()), models: Mutex::default(), refreshes_answered: AtomicUsize::new(0) }
    }
}

impl Provider for FakeProvider {
    fn api(&self) -> Api {
        Api::AnthropicMessages
    }

    fn stream(&self, model: &Model, ctx: &Context, opts: &StreamOptions, _auth: &ResolvedAuth, sink: Sink) {
        if !is_title(ctx) {
            self.requests.lock().unwrap().push(ctx.clone());
            self.models.lock().unwrap().push(model.id.to_string());
        }
        (self.respond)(ctx, opts, sink);
        if std::thread::current().name() == Some(crate::agent_loop::REFRESH_THREAD) {
            self.refreshes_answered.fetch_add(1, Ordering::SeqCst);
        }
    }
}

struct FakeCreds {
    failures: Mutex<Vec<(i64, ErrorClass)>>,
}

impl CredentialSource for FakeCreds {
    fn resolve(&self, provider: &str) -> anyhow::Result<Option<ResolvedAuth>> {
        Ok((provider == "fake").then(|| ResolvedAuth {
            kind: AuthKind::ApiKey,
            token: "test-key".into(),
            account_id: None,
            project_id: None,
            base_url: None,
            headers: Vec::new(),
            credential_id: Some(7),
        }))
    }

    fn report_failure(&self, credential_id: i64, class: ErrorClass) {
        self.failures.lock().unwrap().push((credential_id, class));
    }
}

fn model() -> Model {
    Model {
        provider: "fake".into(),
        id: "m1".into(),
        name: "Fake One".into(),
        api: Api::AnthropicMessages,
        base_url: "http://fake.invalid".into(),
        context_window: 100_000,
        max_tokens: 4096,
        images: false,
        thinking: None,
        pricing: Pricing { input: 3.0, output: 15.0, cache_read: 0.3, cache_write: 3.75 },
        compat: Compat::default(),
        headers: Vec::new(),
    }
}

/// A `read`-named tool: shared, read tier; optionally waits for a gate.
struct ReadTool {
    gate: Option<Arc<Gate>>,
}

impl Tool for ReadTool {
    fn spec(&self) -> dove_llm::ToolSpec {
        dove_llm::ToolSpec {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
            strict: false,
        }
    }

    fn tier(&self, _args: &Json) -> ToolTier {
        ToolTier { tier: Tier::Read, override_reason: None }
    }

    fn run(&self, args: Json, cx: &ToolCx) -> ToolOutput {
        if let Some(gate) = &self.gate {
            gate.wait(cx.abort);
        }
        (cx.progress)("reading…");
        text_output(format!("contents of {}", args["path"].as_str().unwrap_or("?")), false)
    }
}

/// An exclusive, exec-tier tool (like `bash`).
struct RunTool {
    runs: Arc<AtomicUsize>,
}

impl Tool for RunTool {
    fn spec(&self) -> dove_llm::ToolSpec {
        dove_llm::ToolSpec {
            name: "bash".into(),
            description: "Run a command".into(),
            parameters: json!({ "type": "object", "properties": { "command": { "type": "string" } } }),
            strict: false,
        }
    }

    fn tier(&self, args: &Json) -> ToolTier {
        let critical = args["command"].as_str().is_some_and(|c| c.contains("rm -rf /"));
        ToolTier { tier: Tier::Exec, override_reason: critical.then(|| "Deletes the filesystem root".into()) }
    }

    fn concurrency(&self, _args: &Json) -> Concurrency {
        Concurrency::Exclusive
    }

    fn run(&self, args: Json, _cx: &ToolCx) -> ToolOutput {
        self.runs.fetch_add(1, Ordering::SeqCst);
        text_output(format!("ran {}", args["command"].as_str().unwrap_or("?")), false)
    }
}

/// Released by the test; aborts release it too.
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    changed: Condvar,
}

impl Gate {
    fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.changed.notify_all();
    }

    fn wait(&self, abort: &AbortSignal) {
        let mut open = self.open.lock().unwrap();
        while !*open && !abort.is_aborted() {
            open = self.changed.wait_timeout(open, Duration::from_millis(20)).unwrap().0;
        }
    }
}

fn text_output(text: String, is_error: bool) -> ToolOutput {
    ToolOutput { content: vec![Content::Text { text, text_signature: None }], is_error, details: Default::default() }
}

struct Harness {
    session: Session,
    events: smol::channel::Receiver<Event>,
    seen: Vec<Event>,
    provider: Arc<FakeProvider>,
    /// The cache refreshes the runtime sent, in order: the prompt, and
    /// whether it was kept for the user's next message.
    refreshes: Arc<Mutex<Vec<(Context, bool)>>>,
    store: Arc<SessionStore>,
    creds: Arc<FakeCreds>,
    dir: PathBuf,
    cwd: PathBuf,
}

struct Setup {
    respond: Box<Respond>,
    tools: Option<Box<dyn Fn() -> Vec<Arc<dyn Tool>> + Send + Sync>>,
    config: Option<Json>,
    retry_delay: Option<Arc<dyn Fn(u32) -> Duration + Send + Sync>>,
    keep_warm_after: Option<Duration>,
    resume: bool,
    /// An earlier harness's folder to open again, instead of a new one.
    dir: Option<PathBuf>,
    models: Vec<Model>,
    overrides: Overrides,
    mcp: Option<Arc<crate::mcp::McpHub>>,
    /// Pause on a trouble that can be waited out, as the app does.
    pause_on_trouble: bool,
    /// How often a pause looks for the provider coming back.
    try_every: Option<Duration>,
    /// The tools dove gives its agents (a session's `bash`, `service`),
    /// not `tools` nor the test's default pair.
    dove_tools: bool,
    /// When a silent command counts as waiting, or as a server up.
    wait_limits: Option<crate::tools::waiting::Limits>,
}

impl Setup {
    fn new(respond: impl Fn(&Context, &StreamOptions, Sink) + Send + Sync + 'static) -> Self {
        Self {
            respond: Box::new(respond),
            tools: None,
            config: None,
            retry_delay: None,
            keep_warm_after: None,
            resume: false,
            dir: None,
            models: vec![model()],
            overrides: Overrides::default(),
            mcp: None,
            pause_on_trouble: false,
            try_every: None,
            dove_tools: false,
            wait_limits: None,
        }
    }
}

static DIRS: AtomicUsize = AtomicUsize::new(0);

impl Harness {
    fn start(setup: Setup) -> Self {
        Self::start_with_files(setup, &[])
    }

    /// [`Self::start`] in a project holding `files` (path, text).
    fn start_with_files(setup: Setup, files: &[(&str, &str)]) -> Self {
        let dir = setup.dir.unwrap_or_else(|| {
            let n = DIRS.fetch_add(1, Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!("dove-agent-loop-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            dir
        });
        let cwd = dir.join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        for (path, text) in files {
            let path = cwd.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let agent_dir = dir.join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        if let Some(config) = &setup.config {
            std::fs::write(agent_dir.join("config.json"), config.to_string()).unwrap();
        }
        let provider = Arc::new(FakeProvider::new(setup.respond));
        let mut providers = Providers::default();
        providers.register(provider.clone());
        let creds = Arc::new(FakeCreds { failures: Mutex::new(Vec::new()) });
        let store = Arc::new(SessionStore::open(&agent_dir).unwrap());
        let mut hooks = Hooks {
            tools: (!setup.dove_tools).then(|| {
                setup.tools.unwrap_or_else(|| {
                    Box::new(|| vec![Arc::new(ReadTool { gate: None }) as Arc<dyn Tool>, Arc::new(TaskTool::new(&[], false))])
                })
            }),
            ..Hooks::default()
        };
        if let Some(limits) = setup.wait_limits {
            hooks.wait_limits = limits;
        }
        if let Some(delay) = setup.retry_delay {
            hooks.retry_delay = delay;
        }
        if let Some(after) = setup.keep_warm_after {
            hooks.keep_warm_after = after;
        }
        hooks.pause_on_trouble = setup.pause_on_trouble;
        if let Some(every) = setup.try_every {
            hooks.try_every = every;
        }
        let refreshes = Arc::new(Mutex::new(Vec::new()));
        let sent = refreshes.clone();
        hooks.refreshing = Arc::new(move |ctx: &Context, idle| sent.lock().unwrap().push((ctx.clone(), idle)));
        let resume = setup.resume.then(|| store.list_recent(&cwd, 1).unwrap()[0].id.clone());
        let deps = RuntimeDeps {
            providers: Arc::new(providers),
            catalog: Arc::new(Catalog::from_models(setup.models)),
            creds: creds.clone(),
            sessions: store.clone(),
            mcp: setup.mcp,
            agent_dir,
            overrides: setup.overrides,
        };
        let options = StartOptions { cwd: cwd.clone(), model: None, resume, flow: None };
        let session = start_with(deps, options, hooks).unwrap();
        let events = session.events();
        Self { session, events, seen: Vec::new(), provider, refreshes, store, creds, dir, cwd }
    }

    fn send(&self, command: Command) {
        self.session.send(command).unwrap();
    }

    /// Events until `done` matches one (which is returned), or panic.
    fn until(&mut self, what: &str, done: impl Fn(&Event) -> bool) -> Event {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = smol::block_on(smol::future::or(async { self.events.recv().await.ok() }, async {
                smol::Timer::after(left).await;
                None
            }));
            let Some(event) = event else { panic!("timed out waiting for {what}; saw {:#?}", self.seen) };
            self.seen.push(event.clone());
            if done(&event) {
                return event;
            }
        }
    }

    fn until_status(&mut self, status: Status) {
        let what = format!("{status:?}");
        self.until(&what, |event| matches!(event, Event::Status(s) if *s == status));
    }

    /// The session's title: asked for as the first prompt is saved, it may
    /// have come before the turn's end or after.
    fn until_title(&mut self) -> String {
        let seen = self.seen.iter().find_map(|event| match event {
            Event::Title(title) => Some(title.clone()),
            _ => None,
        });
        if let Some(title) = seen {
            return title;
        }
        match self.until("title", |event| matches!(event, Event::Title(_))) {
            Event::Title(title) => title,
            _ => unreachable!(),
        }
    }

    /// Take in the events sent so far, without waiting.
    fn drain(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            self.seen.push(event);
        }
    }

    fn requests(&self) -> Vec<Context> {
        self.provider.requests.lock().unwrap().clone()
    }

    fn branch(&self) -> Vec<EntryBody> {
        let sessions = self.store.list_recent(&self.cwd, 10).unwrap();
        self.store.branch(&sessions[0].id).unwrap().into_iter().map(|entry| entry.body).collect()
    }

    fn tool_items(&self) -> Vec<dove_agent_model::ToolCall> {
        self.seen
            .iter()
            .filter_map(|event| match event {
                Event::ItemAdded(Item::Tool(call)) | Event::ItemUpdated(Item::Tool(call)) => Some(call.clone()),
                _ => None,
            })
            .collect()
    }

    fn notices(&self, level: NoticeLevel) -> Vec<String> {
        self.seen
            .iter()
            .filter_map(|event| match event {
                Event::ItemAdded(Item::Notice { level: l, text, .. }) if *l == level => Some(text.clone()),
                _ => None,
            })
            .collect()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.session.send(Command::Close);
        smol::block_on(smol::future::or(
            async {
                while let Ok(event) = self.events.recv().await {
                    if matches!(event, Event::Exited { .. }) {
                        break;
                    }
                }
            },
            async {
                smol::Timer::after(Duration::from_secs(5)).await;
            },
        ));
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn is_title(ctx: &Context) -> bool {
    ctx.system.first().is_some_and(|system| system == TITLE_PROMPT)
}

/// The user messages' text, without the project digest opening the first.
fn user_texts(ctx: &Context) -> Vec<String> {
    ctx.messages
        .iter()
        .filter_map(|message| match message {
            Message::User(user) => Some(own_text(&user.content)),
            _ => None,
        })
        .collect()
}

fn own_text(content: &[Content]) -> String {
    let own: Vec<Content> = content
        .iter()
        .filter(|block| !matches!(block, Content::Text { text, .. } if crate::prompt::digest::is_digest(text)))
        .cloned()
        .collect();
    crate::agent_loop::text_of(&own)
}

fn results(ctx: &Context) -> Vec<(String, String, bool)> {
    ctx.messages
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some((
                result.tool_name.clone(),
                crate::agent_loop::text_of(&result.content),
                result.is_error,
            )),
            _ => None,
        })
        .collect()
}

fn message(content: Vec<Content>, stop_reason: StopReason, error: Option<&str>) -> AssistantMessage {
    AssistantMessage {
        content,
        api: Api::AnthropicMessages,
        provider: "fake".into(),
        model: "m1".into(),
        usage: Usage { input: 1000, output: 200, ..Usage::default() },
        stop_reason,
        error_message: error.map(str::to_owned),
        response_id: None,
        timestamp: crate::agent_loop::now_ms(),
    }
}

fn text(text: &str) -> Content {
    Content::Text { text: text.into(), text_signature: None }
}

fn call(id: &str, name: &str, arguments: Json) -> Content {
    Content::ToolCall { id: id.into(), name: name.into(), arguments, thought_signature: None }
}

/// Stream `content` as deltas, then finish with it.
fn reply(sink: Sink, content: Vec<Content>, stop_reason: StopReason) {
    for (index, block) in content.iter().enumerate() {
        match block {
            Content::Text { text, .. } => {
                for piece in [&text[..text.len() / 2], &text[text.len() / 2..]] {
                    let _ = sink(StreamEvent::TextDelta { index, delta: piece.to_owned() });
                }
            },
            Content::ToolCall { id, name, arguments, .. } => {
                let _ = sink(StreamEvent::ToolCallStart { index, id: id.clone(), name: name.clone() });
                let _ = sink(StreamEvent::ToolCallDelta { index, partial_json: arguments.to_string() });
            },
            _ => {},
        }
    }
    let _ = sink(StreamEvent::Done(message(content, stop_reason, None)));
}

fn title_reply(ctx: &Context, sink: Sink) -> bool {
    if is_title(ctx) {
        reply(sink, vec![text("<title>Reading a file</title>")], StopReason::Stop);
        return true;
    }
    false
}

#[test]
fn a_full_turn_streams_runs_tools_persists_and_titles() {
    let mut h = Harness::start(Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if results(ctx).is_empty() {
            reply(sink, vec![text("Let me look."), call("c1", "read", json!({ "path": "a.txt" }))], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("It says hello.")], StopReason::Stop);
        }
    }));
    let models = h.until("models", |event| matches!(event, Event::Models { .. }));
    let Event::Models { current, available } = models else { unreachable!() };
    assert_eq!(current.as_deref(), Some("fake/m1"));
    assert_eq!(&*available[0].id, "fake/m1");
    h.until_status(Status::Idle);

    h.send(Command::Prompt { text: "What's in a.txt?".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    assert_eq!(h.until_title(), "Reading a file");

    // Items: the user echo, streamed text, the tool Pending → Running → Done.
    assert!(h.seen.iter().any(|e| matches!(e, Event::ItemAdded(Item::User { text, .. }) if text == "What's in a.txt?")));
    assert!(h.seen.iter().any(|e| matches!(e, Event::TextDelta { delta, .. } if delta == " look.")));
    let statuses: Vec<ToolStatus> = h.tool_items().iter().map(|call| call.status).collect();
    assert_eq!(statuses.first(), Some(&ToolStatus::Pending));
    assert!(statuses.contains(&ToolStatus::Running));
    let last = h.tool_items().pop().unwrap();
    assert_eq!((last.status, last.output.as_str(), last.title.as_str()), (ToolStatus::Done, "contents of a.txt", "read: a.txt"));
    assert!(last.duration.is_some());

    // Usage after each assistant message, priced from the catalog.
    let usage: Vec<_> = h.seen.iter().filter_map(|e| if let Event::Usage(u) = e { Some(u.clone()) } else { None }).collect();
    let total = usage.last().unwrap();
    assert_eq!((total.input_tokens, total.output_tokens), (2000, 400));
    // 2 × (1000 × $3/M + 200 × $15/M)
    assert!((total.cost_usd.unwrap() - 0.012).abs() < 1e-9);
    assert!((total.context_used.unwrap() - 0.012).abs() < 1e-6);

    // The second request carries the tool result.
    let requests = h.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(results(&requests[1]), [("read".to_owned(), "contents of a.txt".to_owned(), false)]);
    assert!(requests[0].tools.iter().any(|tool| tool.name == "read"));

    // Every entry is persisted, model first.
    let kinds: Vec<&str> = h
        .branch()
        .iter()
        .map(|body| match body {
            EntryBody::ModelChange { .. } => "model",
            EntryBody::ThinkingLevelChange { .. } => "thinking",
            EntryBody::Custom { custom_type, .. } if custom_type == crate::session::context::TURN_START => "start",
            EntryBody::Message { message: Message::User(_) } => "user",
            EntryBody::Message { message: Message::Assistant(_) } => "assistant",
            EntryBody::Message { message: Message::ToolResult(_) } => "result",
            _ => "other",
        })
        .collect();
    assert_eq!(kinds, ["model", "thinking", "start", "user", "assistant", "result", "assistant"]);
    let info = &h.store.list_recent(&h.cwd, 1).unwrap()[0];
    assert_eq!(info.title.as_deref(), Some("Reading a file"));
}

#[test]
fn resume_replays_the_branch() {
    let respond = |ctx: &Context, _: &StreamOptions, sink: Sink| {
        if !title_reply(ctx, sink) {
            reply(sink, vec![text("Hello again.")], StopReason::Stop);
        }
    };
    let dir;
    {
        let mut h = Harness::start(Setup::new(respond));
        h.send(Command::Prompt { text: "hi".into(), attachments: Vec::new() });
        h.until_status(Status::Done);
        h.until_title();
        dir = h.dir.clone();
        // Keep the directory for the second start.
        h.dir = std::env::temp_dir().join("dove-agent-loop-nonexistent");
    }
    let _cleanup = Cleanup(dir.clone());
    // Reopen the same store and resume the newest session.
    let store = Arc::new(SessionStore::open(&dir.join("agent")).unwrap());
    let cwd = dir.join("project");
    let id = store.list_recent(&cwd, 1).unwrap()[0].id.clone();
    let provider = Arc::new(FakeProvider::new(Box::new(respond)));
    let mut providers = Providers::default();
    providers.register(provider);
    let deps = RuntimeDeps {
        providers: Arc::new(providers),
        catalog: Arc::new(Catalog::from_models(vec![model()])),
        creds: Arc::new(FakeCreds { failures: Mutex::new(Vec::new()) }),
        sessions: store,
        mcp: None,
        agent_dir: dir.join("agent"),
        overrides: Overrides::default(),
    };
    let session = start_with(deps, StartOptions { cwd, model: None, resume: Some(id), flow: None }, Hooks::default()).unwrap();
    let events = session.events();
    let mut seen = Vec::new();
    while !matches!(seen.last(), Some(Event::Status(Status::Idle))) {
        seen.push(smol::block_on(events.recv()).unwrap());
    }
    assert!(seen.iter().any(|e| matches!(e, Event::ItemAdded(Item::User { text, .. }) if text == "hi")));
    assert!(seen.iter().any(|e| matches!(e, Event::ItemAdded(Item::Assistant { text, .. }) if text == "Hello again.")));
    assert!(seen.iter().any(|e| matches!(e, Event::Title(title) if title == "Reading a file")));
    assert!(seen.iter().any(|e| matches!(e, Event::Models { current: Some(current), .. } if &**current == "fake/m1")));
}

/// A chat whose last run was stopped says so when dove opens it again:
/// its run's end comes back after its node states.
#[test]
fn resume_replays_how_the_last_run_ended() {
    let respond = |ctx: &Context, _: &StreamOptions, sink: Sink| {
        if !title_reply(ctx, sink) {
            reply(sink, vec![text("Hello again.")], StopReason::Stop);
        }
    };
    let dir;
    {
        let mut h = Harness::start(Setup::new(respond));
        h.send(Command::Prompt { text: "hi".into(), attachments: Vec::new() });
        h.until_status(Status::Done);
        h.until_title();
        dir = h.dir.clone();
        h.dir = std::env::temp_dir().join("dove-agent-loop-nonexistent");
    }
    let _cleanup = Cleanup(dir.clone());
    let store = Arc::new(SessionStore::open(&dir.join("agent")).unwrap());
    let cwd = dir.join("project");
    let id = store.list_recent(&cwd, 1).unwrap()[0].id.clone();
    let saved = store.last_flow_run(&id).unwrap().expect("the prompt ran the session's flow");
    // As a Stop leaves it.
    store.flow_run_finished(&saved.run, 0, "stopped", 0.04).unwrap();
    let provider = Arc::new(FakeProvider::new(Box::new(respond)));
    let mut providers = Providers::default();
    providers.register(provider);
    let deps = RuntimeDeps {
        providers: Arc::new(providers),
        catalog: Arc::new(Catalog::from_models(vec![model()])),
        creds: Arc::new(FakeCreds { failures: Mutex::new(Vec::new()) }),
        sessions: store,
        mcp: None,
        agent_dir: dir.join("agent"),
        overrides: Overrides::default(),
    };
    let session = start_with(deps, StartOptions { cwd, model: None, resume: Some(id), flow: None }, Hooks::default()).unwrap();
    let events = session.events();
    let mut seen = Vec::new();
    while !matches!(seen.last(), Some(Event::Status(Status::Idle))) {
        seen.push(smol::block_on(events.recv()).unwrap());
    }
    let ended: Vec<&RunOutcome> = seen
        .iter()
        .filter_map(|event| match event {
            Event::Flow(FlowEvent::RunFinished { run, outcome, .. }) if **run == *saved.run => Some(outcome),
            _ => None,
        })
        .collect();
    assert_eq!(ended, [&RunOutcome::Stopped], "{seen:#?}");
}

#[test]
fn resuming_a_cut_off_turn_closes_its_calls() {
    let respond = |ctx: &Context, _: &StreamOptions, sink: Sink| {
        if !title_reply(ctx, sink) {
            reply(sink, vec![text("Hello.")], StopReason::Stop);
        }
    };
    let dir;
    {
        let mut h = Harness::start(Setup::new(respond));
        h.send(Command::Prompt { text: "hi".into(), attachments: Vec::new() });
        h.until_status(Status::Done);
        h.until_title();
        dir = h.dir.clone();
        h.dir = std::env::temp_dir().join("dove-agent-loop-nonexistent");
    }
    let _cleanup = Cleanup(dir.clone());
    let store = Arc::new(SessionStore::open(&dir.join("agent")).unwrap());
    let cwd = dir.join("project");
    let id = store.list_recent(&cwd, 1).unwrap()[0].id.clone();
    // dove closed while a step's tools ran: the calls were saved, their
    // results never were.
    let started = EntryBody::Custom { custom_type: crate::session::context::TURN_START.into(), data: json!(null) };
    store.append(&id, started).unwrap();
    store.append(&id, EntryBody::Message { message: Message::User(dove_llm::UserMessage { content: vec![text("go on")], timestamp: 5 }) }).unwrap();
    let cut_off = message(vec![call("b1", "bash", json!({ "command": "sleep 100" }))], StopReason::ToolUse, None);
    store.append(&id, EntryBody::Message { message: Message::Assistant(cut_off) }).unwrap();

    let provider = Arc::new(FakeProvider::new(Box::new(respond)));
    let mut providers = Providers::default();
    providers.register(provider);
    let deps = RuntimeDeps {
        providers: Arc::new(providers),
        catalog: Arc::new(Catalog::from_models(vec![model()])),
        creds: Arc::new(FakeCreds { failures: Mutex::new(Vec::new()) }),
        sessions: store.clone(),
        mcp: None,
        agent_dir: dir.join("agent"),
        overrides: Overrides::default(),
    };
    let session =
        start_with(deps, StartOptions { cwd, model: None, resume: Some(id.clone()), flow: None }, Hooks::default()).unwrap();
    let events = session.events();
    let mut seen = Vec::new();
    // It comes back interrupted (not idle, not failed), and says what Resume does.
    while !matches!(seen.last(), Some(Event::Status(Status::Interrupted))) {
        seen.push(smol::block_on(events.recv()).unwrap());
    }
    assert!(
        seen.iter().any(|e| matches!(e, Event::ItemAdded(Item::Notice { level: NoticeLevel::Warning, text, .. })
            if text.contains("(`bash` never finished). Resume goes on from where it stopped"))),
        "{seen:#?}"
    );
    let last = store.branch(&id).unwrap().pop().unwrap();
    assert!(
        matches!(&last.body, EntryBody::Message { message: Message::ToolResult(result) }
            if result.tool_call_id == "b1" && result.is_error),
        "{last:?}"
    );
}

/// dove's prompt card reads the code a question carries back from the
/// message's text (`panes/agent/code_context.rs`), so a resumed chat must
/// give the text back exactly: fences, blank lines and trailing newline.
#[test]
fn resume_gives_a_prompt_with_code_back_byte_for_byte() {
    const PROMPT: &str = "Explain `queue` (local), used at `tests/queue_test.cpp:6`.\n\
        \nThe language server's declaration:\n\n```cpp\n// In main\nrender::Queue queue\n```\n\
        \nLines 2-4 of `tests/queue_test.cpp`:\n\n```cpp\n\nint main() {\n    render::Queue queue;\n```\n";
    let respond = |ctx: &Context, _: &StreamOptions, sink: Sink| {
        if !title_reply(ctx, sink) {
            reply(sink, vec![text("A local queue.")], StopReason::Stop);
        }
    };
    let dir;
    {
        let mut h = Harness::start(Setup::new(respond));
        h.send(Command::Prompt { text: PROMPT.into(), attachments: Vec::new() });
        h.until_status(Status::Done);
        h.until_title();
        dir = h.dir.clone();
        h.dir = std::env::temp_dir().join("dove-agent-loop-nonexistent");
    }
    let _cleanup = Cleanup(dir.clone());
    let store = Arc::new(SessionStore::open(&dir.join("agent")).unwrap());
    let cwd = dir.join("project");
    let id = store.list_recent(&cwd, 1).unwrap()[0].id.clone();
    let provider = Arc::new(FakeProvider::new(Box::new(respond)));
    let mut providers = Providers::default();
    providers.register(provider);
    let deps = RuntimeDeps {
        providers: Arc::new(providers),
        catalog: Arc::new(Catalog::from_models(vec![model()])),
        creds: Arc::new(FakeCreds { failures: Mutex::new(Vec::new()) }),
        sessions: store,
        mcp: None,
        agent_dir: dir.join("agent"),
        overrides: Overrides::default(),
    };
    let session = start_with(deps, StartOptions { cwd, model: None, resume: Some(id), flow: None }, Hooks::default()).unwrap();
    let events = session.events();
    let mut seen = Vec::new();
    while !matches!(seen.last(), Some(Event::Status(Status::Idle))) {
        seen.push(smol::block_on(events.recv()).unwrap());
    }
    let replayed: Vec<&str> = seen
        .iter()
        .filter_map(|e| match e {
            Event::ItemAdded(Item::User { text, .. }) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(replayed, [PROMPT]);
}

fn plan_tools() -> Option<Box<dyn Fn() -> Vec<Arc<dyn Tool>> + Send + Sync>> {
    Some(Box::new(|| vec![Arc::new(PlanTool::new()) as Arc<dyn Tool>]))
}

fn reminders(h: &Harness) -> usize {
    h.branch()
        .iter()
        .filter(|body| matches!(body, EntryBody::CustomMessage { custom_type, .. } if custom_type == "dove_plan_reminder"))
        .count()
}

#[test]
fn a_turn_that_ends_with_open_plan_items_is_reminded_once() {
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if results(ctx).is_empty() {
            let plan = json!({ "set": [{ "text": "Write it", "status": "doing" }, { "text": "Test it" }] });
            reply(sink, vec![call("t1", "plan", plan)], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("Stopping here.")], StopReason::Stop);
        }
    });
    setup.tools = plan_tools();
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "Write and test it".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    let requests: Vec<Context> = h.requests().into_iter().filter(|ctx| !is_title(ctx)).collect();
    // The call, the reply that stopped, the reply to the reminder (which ends the turn).
    assert_eq!(requests.len(), 3);
    let last = user_texts(&requests[2]).pop().unwrap();
    assert!(last.contains("plan still has open items") && last.contains("[>] 1 Write it"), "{last}");
    assert_eq!(reminders(&h), 1);
    // The reminder isn't a chat item; the plan is.
    assert!(!h.seen.iter().any(|e| matches!(e, Event::ItemAdded(Item::User { text, .. }) if text.contains("open items"))));
    assert!(h.seen.iter().any(|e| matches!(e, Event::ItemAdded(Item::Plan { entries, .. }) if entries.len() == 2)));
}

#[test]
fn a_reply_that_closes_the_plan_ends_the_turn() {
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        match results(ctx).len() {
            0 => {
                let plan = json!({ "set": [{ "text": "Write it", "status": "doing" }, { "text": "Test it" }] });
                reply(sink, vec![call("t1", "plan", plan)], StopReason::ToolUse)
            },
            // Text with ticks that leave an item open: the turn goes on.
            1 => {
                let update = json!({ "update": [{ "id": 1, "status": "done" }] });
                reply(sink, vec![text("Written."), call("t2", "plan", update)], StopReason::ToolUse)
            },
            _ => {
                let update = json!({ "update": [{ "id": 2, "status": "done" }] });
                reply(sink, vec![text("Done: written and tested."), call("t3", "plan", update)], StopReason::ToolUse)
            },
        }
    });
    setup.tools = plan_tools();
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "Write and test it".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    let requests: Vec<Context> = h.requests().into_iter().filter(|ctx| !is_title(ctx)).collect();
    // No request after the reply that closed the plan, and no reminder.
    assert_eq!(requests.len(), 3);
    assert_eq!(reminders(&h), 0);
}

#[test]
fn a_resumed_session_keeps_its_plan() {
    let first = |ctx: &Context, _: &StreamOptions, sink: Sink| {
        if title_reply(ctx, sink) {
            return;
        }
        match results(ctx).len() {
            0 => reply(sink, vec![call("t1", "plan", json!({ "set": ["Write it", "Test it"] }))], StopReason::ToolUse),
            1 => {
                let update = json!({ "update": [{ "id": 1, "status": "done" }, { "id": 2, "status": "doing" }] });
                reply(sink, vec![call("t2", "plan", update)], StopReason::ToolUse)
            },
            _ => reply(sink, vec![text("Later.")], StopReason::Stop),
        }
    };
    let dir;
    {
        let mut setup = Setup::new(first);
        setup.tools = plan_tools();
        let mut h = Harness::start(setup);
        h.until_status(Status::Idle);
        h.send(Command::Prompt { text: "Write and test it".into(), attachments: Vec::new() });
        h.until_status(Status::Done);
        dir = h.dir.clone();
        h.dir = std::env::temp_dir().join("dove-agent-loop-nonexistent");
    }
    let _cleanup = Cleanup(dir.clone());
    let store = Arc::new(SessionStore::open(&dir.join("agent")).unwrap());
    let cwd = dir.join("project");
    let id = store.list_recent(&cwd, 1).unwrap()[0].id.clone();
    // The resumed agent looks at its list first.
    let provider = Arc::new(FakeProvider::new(Box::new(|ctx: &Context, _: &StreamOptions, sink: Sink| {
        if title_reply(ctx, sink) {
            return;
        }
        match results(ctx).len() {
            2 => reply(sink, vec![call("t3", "plan", json!({ "view": true }))], StopReason::ToolUse),
            _ => reply(sink, vec![text("Done.")], StopReason::Stop),
        }
    })));
    let mut providers = Providers::default();
    providers.register(provider.clone());
    let deps = RuntimeDeps {
        providers: Arc::new(providers),
        catalog: Arc::new(Catalog::from_models(vec![model()])),
        creds: Arc::new(FakeCreds { failures: Mutex::new(Vec::new()) }),
        sessions: store,
        mcp: None,
        agent_dir: dir.join("agent"),
        overrides: Overrides::default(),
    };
    let hooks = Hooks { tools: plan_tools(), ..Hooks::default() };
    let session = start_with(deps, StartOptions { cwd, model: None, resume: Some(id), flow: None }, hooks).unwrap();
    let events = session.events();
    let mut seen = Vec::new();
    while !matches!(seen.last(), Some(Event::Status(Status::Idle))) {
        seen.push(smol::block_on(events.recv()).unwrap());
    }
    // The chat shows the list again.
    let shown = seen.iter().find_map(|e| match e {
        Event::ItemAdded(Item::Plan { entries, .. }) => Some(entries.iter().map(|entry| entry.status).collect::<Vec<_>>()),
        _ => None,
    });
    assert_eq!(shown, Some(vec![dove_agent_model::PlanStatus::Done, dove_agent_model::PlanStatus::InProgress]));
    session.send(Command::Prompt { text: "Go on".into(), attachments: Vec::new() }).unwrap();
    while !matches!(seen.last(), Some(Event::Status(Status::Done))) {
        seen.push(smol::block_on(events.recv()).unwrap());
    }
    let requests: Vec<Context> = provider.requests.lock().unwrap().iter().filter(|ctx| !is_title(ctx)).cloned().collect();
    let (name, view, is_error) = results(&requests[1]).pop().unwrap();
    assert_eq!(name, "plan");
    assert!(!is_error);
    assert!(view.contains("[x] 1 Write it") && view.contains("[>] 2 Test it"), "the tool goes on with the plan: {view}");
}

struct Cleanup(PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn abort_mid_stream_saves_an_aborted_message_and_placeholders() {
    // Set once the arguments are sent: the cancel goes after them, through
    // the same inbox, so they are in the message it saves.
    let streamed = Arc::new(AtomicBool::new(false));
    let sent = streamed.clone();
    let mut h = Harness::start(Setup::new(move |ctx, opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let _ = sink(StreamEvent::TextDelta { index: 0, delta: "Reading".into() });
        let _ = sink(StreamEvent::ToolCallStart { index: 1, id: "c1".into(), name: "read".into() });
        let _ = sink(StreamEvent::ToolCallDelta { index: 1, partial_json: "{\"path\":\"a.txt\"}".into() });
        sent.store(true, Ordering::SeqCst);
        while !opts.abort.is_aborted() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = sink(StreamEvent::Done(message(Vec::new(), StopReason::Aborted, Some("Request was aborted"))));
    }));
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "read it".into(), attachments: Vec::new() });
    h.until("the tool call", |event| matches!(event, Event::ItemAdded(Item::Tool(_))));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !streamed.load(Ordering::SeqCst) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    h.send(Command::Cancel);
    h.until_status(Status::Idle);

    let last = h.tool_items().pop().unwrap();
    assert_eq!(last.status, ToolStatus::Failed);
    assert_eq!(last.output, crate::agent_loop::unran_text(crate::agent_loop::Unran::Stopped { running: false }));
    let branch = h.branch();
    let assistant = branch.iter().find_map(|body| match body {
        EntryBody::Message { message: Message::Assistant(message) } => Some(message.clone()),
        _ => None,
    });
    let assistant = assistant.expect("the aborted message is saved");
    assert_eq!(assistant.stop_reason, StopReason::Aborted);
    assert_eq!(assistant.error_message.as_deref(), Some(crate::agent_loop::ABORTED));
    assert!(matches!(&assistant.content[0], Content::Text { text, .. } if text == "Reading"));
    assert!(matches!(&assistant.content[1], Content::ToolCall { id, arguments, .. } if id == "c1" && arguments["path"] == "a.txt"));
    // Stopped before the provider counted it, yet paid for: estimated from
    // the request and from what streamed ("Reading" and the arguments, 23 characters).
    assert!(assistant.usage.estimated);
    assert_eq!(assistant.usage.output, 6);
    assert!(assistant.usage.input > 0 && assistant.usage.cost.total > 0.0, "{:?}", assistant.usage);
    let placeholder = branch.iter().find_map(|body| match body {
        EntryBody::Message { message: Message::ToolResult(result) } => Some(result.clone()),
        _ => None,
    });
    let placeholder = placeholder.expect("a placeholder result");
    assert!(placeholder.is_error);
    assert_eq!(placeholder.tool_call_id, "c1");
}

/// Stopped while it thinks, the next message goes to the model once.
#[test]
fn the_message_after_a_stop_is_sent_once() {
    let mut h = Harness::start(Setup::new(move |ctx, opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if user_texts(ctx).last().is_some_and(|text| text == "think slowly") {
            let _ = sink(StreamEvent::ThinkingDelta { index: 0, delta: "Hmm".into() });
            while !opts.abort.is_aborted() {
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = sink(StreamEvent::Done(message(Vec::new(), StopReason::Aborted, Some("Request was aborted"))));
            return;
        }
        reply(sink, vec![text("hi")], StopReason::Stop);
    }));
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "think slowly".into(), attachments: Vec::new() });
    h.until("the thinking", |event| matches!(event, Event::ItemAdded(Item::Thinking { .. })));
    h.send(Command::Cancel);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "hello again".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    std::thread::sleep(Duration::from_millis(1200));
    let sent = h.requests().iter().filter(|ctx| user_texts(ctx).last().is_some_and(|text| text == "hello again")).count();
    assert_eq!(sent, 1, "{:#?}", h.seen);
}

#[test]
fn a_steer_is_injected_after_the_batch_and_skips_unstarted_calls() {
    let gate = Arc::new(Gate::default());
    let runs = Arc::new(AtomicUsize::new(0));
    let (tool_gate, tool_runs) = (gate.clone(), runs.clone());
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if results(ctx).is_empty() {
            reply(
                sink,
                vec![call("c1", "read", json!({ "path": "slow.txt" })), call("c2", "bash", json!({ "command": "ls" }))],
                StopReason::ToolUse,
            );
        } else {
            reply(sink, vec![text("Changing course.")], StopReason::Stop);
        }
    });
    setup.tools = Some(Box::new(move || {
        vec![
            Arc::new(ReadTool { gate: Some(tool_gate.clone()) }) as Arc<dyn Tool>,
            Arc::new(RunTool { runs: tool_runs.clone() }),
        ]
    }));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "go".into(), attachments: Vec::new() });
    h.until("read running", |event| {
        matches!(event, Event::ItemUpdated(Item::Tool(call)) if call.status == ToolStatus::Running && call.title == "read: slow.txt")
    });
    h.send(Command::Steer { text: "stop, do something else".into(), attachments: Vec::new() });
    // Let the steer land before the shared call finishes.
    std::thread::sleep(Duration::from_millis(100));
    gate.open();
    h.until_status(Status::Done);

    assert_eq!(runs.load(Ordering::SeqCst), 0, "the exclusive call after the steer never ran");
    let requests = h.requests();
    assert_eq!(requests.len(), 2);
    let second = &requests[1];
    let results = results(second);
    assert_eq!(results[0], ("read".to_owned(), "contents of slow.txt".to_owned(), false));
    assert_eq!(results[1].0, "bash");
    assert_eq!((results[1].1.as_str(), results[1].2), (crate::agent_loop::SKIPPED, true));
    // The steer comes after the batch's results, before the next request.
    assert!(matches!(second.messages.last(), Some(Message::User(user)) if crate::agent_loop::text_of(&user.content) == "stop, do something else"));
}

/// A steer the loop had not taken when the turn was stopped stays in the
/// conversation (the next turn's model reads it), and the loop says so
/// before it shows it: a UI must not show it as delivered.
#[test]
fn a_steer_waiting_when_the_turn_is_stopped_is_kept_and_said_to_be_unread() {
    let gate = Arc::new(Gate::default());
    let tool_gate = gate.clone();
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if results(ctx).is_empty() {
            reply(sink, vec![call("c1", "read", json!({ "path": "slow.txt" }))], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("Going on.")], StopReason::Stop);
        }
    });
    setup.tools = Some(Box::new(move || vec![Arc::new(ReadTool { gate: Some(tool_gate.clone()) }) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "go".into(), attachments: Vec::new() });
    h.until("read running", |event| {
        matches!(event, Event::ItemUpdated(Item::Tool(call)) if call.status == ToolStatus::Running && call.title == "read: slow.txt")
    });
    h.send(Command::Steer { text: "use pnpm".into(), attachments: Vec::new() });
    h.send(Command::Cancel);
    // Let both land before the call returns.
    std::thread::sleep(Duration::from_millis(100));
    gate.open();
    h.until_status(Status::Idle);

    let unread = dove_agent_model::Deferred::Unread { messages: 1 };
    let said = h.seen.iter().position(|event| matches!(event, Event::Deferred(deferred) if *deferred == unread));
    let said = said.unwrap_or_else(|| panic!("the loop never said the steer was not read: {:#?}", h.seen));
    assert!(
        matches!(&h.seen[said + 1], Event::ItemAdded(Item::User { text, .. }) if text == "use pnpm"),
        "{:#?}",
        &h.seen[said..]
    );
    assert_eq!(h.requests().len(), 1, "no request went with the steer");

    // The next turn's model reads it, before the new message.
    h.send(Command::Prompt { text: "go on".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    let requests = h.requests();
    let users: Vec<String> = requests[1]
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::User(user) => Some(crate::agent_loop::text_of(&user.content)),
            _ => None,
        })
        .collect();
    assert_eq!(users.iter().map(String::as_str).skip(1).collect::<Vec<_>>(), ["use pnpm", "go on"]);
    // A turn that takes every message says nothing of the kind.
    assert_eq!(h.seen.iter().filter(|event| matches!(event, Event::Deferred(_))).count(), 1);
}

/// Pause ([`Command::Hold`]): the agent stops before its next request (the
/// tool it is running finishes) and makes none while held; let go, it goes
/// on from there with its context as it was, and the turn ends normally.
#[test]
fn a_paused_agent_holds_at_its_next_step_and_goes_on_when_resumed() {
    let gate = Arc::new(Gate::default());
    let tool_gate = gate.clone();
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if results(ctx).is_empty() {
            reply(sink, vec![call("c1", "read", json!({ "path": "slow.txt" }))], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("Read it.")], StopReason::Stop);
        }
    });
    setup.tools = Some(Box::new(move || vec![Arc::new(ReadTool { gate: Some(tool_gate.clone()) }) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "go".into(), attachments: Vec::new() });
    h.until("read running", |event| {
        matches!(event, Event::ItemUpdated(Item::Tool(call)) if call.status == ToolStatus::Running && call.title == "read: slow.txt")
    });
    h.send(Command::Hold { agent: None, held: true });
    std::thread::sleep(Duration::from_millis(100));
    gate.open();
    h.until("read done", |event| matches!(event, Event::ItemUpdated(Item::Tool(call)) if call.status == ToolStatus::Done));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(h.requests().len(), 1, "no request while paused");

    h.send(Command::Hold { agent: None, held: false });
    h.until_status(Status::Done);
    let requests = h.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(results(&requests[1]), [("read".to_owned(), "contents of slow.txt".to_owned(), false)], "it goes on with the read's result");
}

/// A shared tool that takes turns ([`ToolCx::after`]); the first call is
/// slow. Records the order calls ran in.
struct TurnTool {
    ran: Arc<Mutex<Vec<u64>>>,
}

impl Tool for TurnTool {
    fn spec(&self) -> dove_llm::ToolSpec {
        dove_llm::ToolSpec {
            name: "turns".into(),
            description: "Take a turn".into(),
            parameters: json!({ "type": "object", "properties": { "n": { "type": "integer" } } }),
            strict: false,
        }
    }

    fn tier(&self, _args: &Json) -> ToolTier {
        ToolTier { tier: Tier::Read, override_reason: None }
    }

    fn run(&self, args: Json, cx: &ToolCx) -> ToolOutput {
        if let Some(after) = cx.after {
            after.wait(cx.abort);
        }
        let n = args["n"].as_u64().unwrap_or_default();
        if n == 1 {
            std::thread::sleep(Duration::from_millis(200));
        }
        self.ran.lock().unwrap().push(n);
        text_output(format!("turn {n}"), false)
    }
}

#[test]
fn shared_calls_of_one_tool_can_take_turns_in_call_order() {
    let ran = Arc::new(Mutex::new(Vec::new()));
    let recorded = ran.clone();
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if results(ctx).is_empty() {
            let calls = vec![
                call("c1", "turns", json!({ "n": 1 })),
                call("c2", "read", json!({ "path": "a.txt" })),
                call("c3", "turns", json!({ "n": 2 })),
                call("c4", "turns", json!({ "n": 3 })),
            ];
            reply(sink, calls, StopReason::ToolUse);
        } else {
            reply(sink, vec![text("Done.")], StopReason::Stop);
        }
    });
    setup.tools = Some(Box::new(move || {
        vec![Arc::new(TurnTool { ran: recorded.clone() }) as Arc<dyn Tool>, Arc::new(ReadTool { gate: None })]
    }));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "go".into(), attachments: Vec::new() });
    h.until_status(Status::Done);

    assert_eq!(*ran.lock().unwrap(), [1, 2, 3], "the slow first call went first");
    assert_eq!(results(&h.requests()[1]).len(), 4);
}

#[test]
fn retries_back_off_per_the_policy() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    let delays = Arc::new(Mutex::new(Vec::new()));
    let recorded = delays.clone();
    let mut setup = Setup::new(move |ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if counter.fetch_add(1, Ordering::SeqCst) < 2 {
            let _ = sink(StreamEvent::Done(message(Vec::new(), StopReason::Error, Some("HTTP 429: rate limited"))));
        } else {
            reply(sink, vec![text("Third time lucky.")], StopReason::Stop);
        }
    });
    setup.retry_delay = Some(Arc::new(move |attempt| {
        let delay = dove_llm::http::retry_delay(attempt);
        recorded.lock().unwrap().push((attempt, delay));
        Duration::from_millis(5)
    }));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "hello".into(), attachments: Vec::new() });
    h.until_status(Status::Done);

    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    let delays = delays.lock().unwrap().clone();
    assert_eq!(delays.iter().map(|(attempt, _)| *attempt).collect::<Vec<_>>(), [1, 2]);
    // min(500·2^(n−1), 8000) × jitter(0.75–1.0)
    for (attempt, delay) in &delays {
        let base = (500u64 << (attempt - 1)).min(8000) as f64;
        let ms = delay.as_secs_f64() * 1000.0;
        assert!(ms >= base * 0.75 - 1.0 && ms <= base + 1.0, "attempt {attempt}: {ms}ms");
    }
    let warnings = h.notices(NoticeLevel::Warning);
    assert_eq!(warnings.len(), 2);
    assert!(warnings[0].contains("HTTP 429") && warnings[0].contains("attempt 1 of 10"));
    // Only the successful message is saved.
    let saved = h
        .branch()
        .into_iter()
        .filter(|body| matches!(body, EntryBody::Message { message: Message::Assistant(_) }))
        .count();
    assert_eq!(saved, 1);
}

#[test]
fn a_wait_the_provider_states_is_kept_before_the_retry() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    let mut setup = Setup::new(move |ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if counter.fetch_add(1, Ordering::SeqCst) == 0 {
            let error = "HTTP 429 (retry after 0.4s): rate_limit_error: This request would exceed your account's rate limit.";
            let _ = sink(StreamEvent::Done(message(Vec::new(), StopReason::Error, Some(error))));
        } else {
            reply(sink, vec![text("Through.")], StopReason::Stop);
        }
    });
    // The backoff alone would retry at once.
    setup.retry_delay = Some(Arc::new(|_| Duration::from_millis(1)));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    let sent = Instant::now();
    h.send(Command::Prompt { text: "hello".into(), attachments: Vec::new() });
    h.until_status(Status::Done);

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert!(sent.elapsed() >= Duration::from_millis(400), "retried after {:?}", sent.elapsed());
    let warnings = h.notices(NoticeLevel::Warning);
    assert!(warnings[0].ends_with("Retrying in 400ms (attempt 1 of 10)."), "{warnings:?}");
}

#[test]
fn try_again_on_an_outage_pause_sends_the_request_again_at_once() {
    let up = Arc::new(AtomicBool::new(false));
    let answers = up.clone();
    let mut setup = Setup::new(move |ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if answers.load(Ordering::SeqCst) {
            reply(sink, vec![text("Back.")], StopReason::Stop);
        } else {
            let _ = sink(StreamEvent::Done(message(Vec::new(), StopReason::Error, Some("HTTP 503: service unavailable"))));
        }
    });
    setup.retry_delay = Some(Arc::new(|_| Duration::from_millis(1)));
    setup.pause_on_trouble = true;
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "hello".into(), attachments: Vec::new() });
    let Event::ApprovalRequested(paused) = h.until("the pause", |e| matches!(e, Event::ApprovalRequested(asked) if asked.id.contains("pause-"))) else {
        unreachable!()
    };
    let said = h.notices(NoticeLevel::Warning);
    // It says what every try ran into: an answer, not an outage (#291).
    assert_eq!(said.last().map(String::as_str), Some("Paused: Fake answered HTTP 503. Its work so far is kept."), "{said:?}");
    let detail = paused.detail.as_deref().unwrap_or_default();
    assert!(detail.contains("what=Fake answered HTTP 503, 10 tries") && paused.title.ends_with("which keeps failing."), "{paused:?}");
    // The provider answers again; Try again (Resume) doesn't wait for the
    // pause's next look a minute later.
    up.store(true, Ordering::SeqCst);
    let sent = Instant::now();
    h.send(Command::Resume);
    h.until_status(Status::Done);
    assert!(sent.elapsed() < Duration::from_secs(10), "went on after {:?}", sent.elapsed());
    assert!(h.seen.iter().any(|e| matches!(e, Event::ApprovalResolved { id } if *id == paused.id)));
}

#[test]
fn a_turn_that_waits_keeps_its_cached_prompt_fresh() {
    let gate = Arc::new(Gate::default());
    let tool_gate = gate.clone();
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if results(ctx).is_empty() {
            reply(sink, vec![text("Building."), call("c1", "read", json!({ "path": "slow.txt" }))], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("Built.")], StopReason::Stop);
        }
    });
    setup.tools = Some(Box::new(move || vec![Arc::new(ReadTool { gate: Some(tool_gate.clone()) }) as Arc<dyn Tool>]));
    // The provider forgets a prompt 40 ms after it last read it.
    setup.keep_warm_after = Some(Duration::from_millis(40));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "build it".into(), attachments: Vec::new() });
    // The command runs for several of those periods: until the request
    // before it has gone out again four times.
    h.until("the tool to start", |e| matches!(e, Event::ItemUpdated(Item::Tool(call)) if call.status == ToolStatus::Running));
    let first = h.requests()[0].clone();
    let deadline = Instant::now() + Duration::from_secs(10);
    while refreshes_of(&h, &first) < 4 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    // Those sent so far are back before the command ends.
    until_answered(&h);
    gate.open();
    h.until_status(Status::Done);
    // One sent as the command ended may still be on its way.
    until_answered(&h);

    // Meanwhile the request before the command was sent again, unchanged,
    // so the provider kept reading (and keeping) that prompt.
    let requests = h.requests();
    let refreshes = refreshes_of(&h, &first);
    assert!((4..=60).contains(&refreshes), "{refreshes} refreshes while the command ran, one due every 40 ms");
    // The turn itself sent one request more (the prompt kept once it was over, which goes out again too).
    let after: Vec<&Context> = requests.iter().filter(|ctx| !results(ctx).is_empty()).collect();
    assert!(!after.is_empty() && after.iter().all(|ctx| *ctx == after[0]), "the turn's own second request");
    // A refresh is paid for like a request: those that were back before
    // the command ended are on the turn's bill, and at most every one sent
    // while the turn ran (its second request's too, on a slow machine).
    let usage = h.seen.iter().rev().find_map(|e| match e {
        Event::Usage(usage) => Some(usage.clone()),
        _ => None,
    });
    let paid = usage.unwrap().input_tokens;
    let waited = refreshes_of(&h, &first) + refreshes_sent(&h, after[0], Some(false));
    assert!((3_000..=1_000 * (2 + waited as u64)).contains(&paid), "{paid} input tokens for {waited} refreshes");
    // With the turn over, what is kept (for the user's next message) is
    // its last request: the one from before the command is sent no more.
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(refreshes_of(&h, &first), refreshes);
}

#[test]
fn a_lead_waiting_for_its_agents_keeps_its_cached_prompt_fresh() {
    let gate = Arc::new(Gate::default());
    let agent_gate = gate.clone();
    let mut setup = Setup::new(move |ctx, opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let users = user_texts(ctx);
        if users[0].contains("look at A") {
            // The agent: at work until the gate opens.
            agent_gate.wait(&opts.abort);
            reply(sink, vec![call("y1", "yield", json!({ "result": "A found" }))], StopReason::ToolUse);
        } else if results(ctx).is_empty() {
            let tasks = json!({ "context": "Survey", "tasks": [{ "agent": "runner", "task": "look at A" }] });
            reply(sink, vec![call("t1", "task", tasks)], StopReason::ToolUse);
        } else if users.len() == 1 {
            reply(sink, vec![text("Started.")], StopReason::Stop);
        } else {
            reply(sink, vec![text("A is found.")], StopReason::Stop);
        }
    });
    setup.tools = Some(Box::new(|| vec![Arc::new(TaskTool::new(&[], false)) as Arc<dyn Tool>]));
    setup.keep_warm_after = Some(Duration::from_millis(40));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "survey".into(), attachments: Vec::new() });
    // The lead's turn is over; its agent works on for several cache
    // lifetimes: until the lead's last request has gone out again three times.
    h.until("the lead's reply", |e| matches!(e, Event::ItemAdded(Item::Assistant { text, .. }) if "Started.".starts_with(text.as_str())));
    let sent_again = |h: &Harness| {
        let requests = h.requests();
        let lead = |ctx: &&Context| !user_texts(ctx)[0].contains("look at A") && !is_title(ctx);
        let last_of_turn = requests.iter().filter(lead).find(|ctx| !results(ctx).is_empty()).cloned();
        last_of_turn.map_or(0, |last| requests.iter().filter(|ctx| **ctx == last).count() - 1)
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while sent_again(&h) < 3 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    gate.open();
    h.until("the report", |e| matches!(e, Event::ItemAdded(Item::Assistant { text, .. }) if "A is found.".starts_with(text.as_str())));
    h.until_status(Status::Done);
    // One sent as the agent finished may still be on its way.
    until_answered(&h);

    // The lead's last request was sent again meanwhile, so the turn the
    // agent's result started read the conversation instead of writing it.
    let refreshes = sent_again(&h);
    assert!((3..=60).contains(&refreshes), "{refreshes} refreshes while the agent worked, one due every 40 ms");
    // The turn that gave the report keeps its own last request now: the
    // one kept through the wait is sent no more.
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(sent_again(&h), refreshes);
}

/// How often the prompt of a conversation left alone is refreshed (`IDLE_REFRESHES`).
const IDLE_REFRESHES: usize = 13;

/// How often `ctx` went out again after it was first sent.
fn refreshes_of(h: &Harness, ctx: &Context) -> usize {
    h.requests().iter().filter(|sent| *sent == ctx).count().saturating_sub(1)
}

/// How many refreshes of `ctx` the runtime sent: kept for the user's next
/// message (`Some(true)`), while a turn waited (`Some(false)`), or either.
fn refreshes_sent(h: &Harness, ctx: &Context, idle: Option<bool>) -> usize {
    let refreshes = h.refreshes.lock().unwrap();
    refreshes.iter().filter(|(sent, kept)| sent == ctx && idle.is_none_or(|idle| *kept == idle)).count()
}

/// Wait, ten seconds at most, until `ctx` has gone out again `times` times
/// for the user's next message.
fn until_refreshed(h: &Harness, ctx: &Context, times: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while refreshes_sent(h, ctx, Some(true)) < times && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Wait until the provider has answered every refresh the runtime sent so
/// far, so none is still on its way and each is accounted (a refresh goes
/// out on a thread of its own).
fn until_answered(h: &Harness) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while h.provider.refreshes_answered.load(Ordering::SeqCst) < h.refreshes.lock().unwrap().len() {
        assert!(Instant::now() < deadline, "a refresh was never answered");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_quiet_conversation_keeps_its_cached_prompt_fresh_for_an_hour() {
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if !title_reply(ctx, sink) {
            reply(sink, vec![text("Done.")], StopReason::Stop);
        }
    });
    setup.keep_warm_after = Some(Duration::from_millis(40));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "first".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    // The turn is over and nothing runs, but the user may write again: its
    // request goes out again, unchanged, every 40 ms. Thirteen times, an
    // hour of the real period; then the user is waited for no longer.
    let first = h.requests()[0].clone();
    until_refreshed(&h, &first, IDLE_REFRESHES);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(refreshes_sent(&h, &first, Some(true)), IDLE_REFRESHES);
    // Each went out unchanged (with those sent while the turn still ran,
    // on a slow machine).
    until_answered(&h);
    let refreshes = refreshes_sent(&h, &first, None);
    assert_eq!(refreshes_of(&h, &first), refreshes);
    assert_eq!(h.requests().len(), 1 + refreshes, "the turn's request and its refreshes");
    // 1 200 tokens are not worth condensing: the prompt was just let go.
    assert!(!h.branch().iter().any(|body| matches!(body, EntryBody::Compaction { .. })));
    // A refresh is paid for like a request: the next usage report carries
    // all of them (and those of its own request sent while it ran, if back).
    h.send(Command::Prompt { text: "second".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    let usage = h.seen.iter().rev().find_map(|e| match e {
        Event::Usage(usage) => Some(usage.clone()),
        _ => None,
    });
    let second = h.requests().into_iter().find(|ctx| user_texts(ctx).len() == 2).unwrap();
    let paid = 1_000 * (2 + refreshes as u64);
    let late = 1_000 * refreshes_sent(&h, &second, Some(false)) as u64;
    let input = usage.unwrap().input_tokens;
    assert!((paid..=paid + late).contains(&input), "{input} input tokens for {refreshes} refreshes");
}

#[test]
fn a_message_to_a_quiet_conversation_reads_the_prompt_kept_for_it() {
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if !title_reply(ctx, sink) {
            reply(sink, vec![text("Done.")], StopReason::Stop);
        }
    });
    setup.keep_warm_after = Some(Duration::from_millis(40));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "first".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    // The user comes back after two cache lifetimes.
    let first = h.requests()[0].clone();
    until_refreshed(&h, &first, 2);
    h.send(Command::Prompt { text: "second".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    // The new turn's request continues the one that was kept (the same
    // system prompt and tools, the same messages first), so the provider
    // reads that much from its cache.
    let second = h.requests().into_iter().find(|ctx| user_texts(ctx).len() == 2).unwrap();
    assert_eq!((&second.system, &second.tools), (&first.system, &first.tools));
    assert_eq!(second.messages[..first.messages.len()], first.messages[..]);
    // Every refresh of the first was sent before the second turn began.
    let before = refreshes_sent(&h, &first, None);
    // From here it is the second turn's request that is kept, its own
    // thirteen times; the first is sent no more.
    until_refreshed(&h, &second, IDLE_REFRESHES);
    std::thread::sleep(Duration::from_millis(200));
    until_answered(&h);
    assert_eq!(refreshes_of(&h, &first), before);
    assert_eq!(refreshes_sent(&h, &second, Some(true)), IDLE_REFRESHES);
    assert_eq!(refreshes_of(&h, &second), refreshes_sent(&h, &second, None));
}

/// A conversation of one 60k-token turn, left alone with `carry_factor`
/// set, at a provider that reads its cache for a hundredth of its input
/// price. The turn's request wrote the conversation into the cache and
/// every refresh reads it there, so the hour it is kept carries it for 2
/// cents at most; sending it again once the cache has let go costs 15 to
/// 20, and condensing it 14 (the notes, mostly).
fn left_alone_at_60k(carry_factor: f64) -> Harness {
    let sent = AtomicUsize::new(0);
    let mut setup = Setup::new(move |ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if asked_for_notes(ctx) {
            reply(sink, vec![text("## Goal\nNOTES")], StopReason::Stop);
            return;
        }
        let _ = sink(StreamEvent::TextDelta { index: 0, delta: "ok".into() });
        let mut answer = message(vec![text("ok")], StopReason::Stop, None);
        let read = if sent.fetch_add(1, Ordering::SeqCst) == 0 { 0 } else { 60_000 };
        answer.usage = Usage { cache_read: read, cache_write: 60_000 - read, output: 200, ..Usage::default() };
        let _ = sink(StreamEvent::Done(answer));
    });
    let mut cheap_reads = model();
    cheap_reads.pricing.cache_read = 0.03;
    setup.models = vec![cheap_reads];
    setup.config = Some(json!({ "compaction": { "keepRecentTokens": 1, "carryFactor": carry_factor } }));
    setup.keep_warm_after = Some(Duration::from_millis(40));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "first".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    h
}

#[test]
fn a_quiet_conversation_is_condensed_before_its_prompt_lapses_when_that_pays() {
    // What it has carried so far (2 cents) is far from half a condensing
    // (7 cents); with the conversation sent again on the user's return it
    // is well beyond.
    let mut h = left_alone_at_60k(0.5);
    let first = h.requests()[0].clone();
    let Event::Compaction(CompactionEvent::Done { summary, .. }) = h.until("condensed", |e| {
        matches!(e, Event::Compaction(CompactionEvent::Done { .. } | CompactionEvent::Failed { .. }))
    }) else {
        panic!("compaction failed: {:#?}", h.seen.last())
    };
    assert!(summary.contains("NOTES"), "{summary}");
    h.until_status(Status::Done);
    // Not before the refreshes were used up, and while the conversation
    // was still cached: the notes were asked for at the end of the request
    // that was kept.
    until_answered(&h);
    let requests = h.requests();
    assert_eq!(refreshes_sent(&h, &first, Some(true)), IDLE_REFRESHES);
    assert_eq!(refreshes_of(&h, &first), refreshes_sent(&h, &first, None));
    let asked = requests.iter().find(|ctx| asked_for_notes(ctx)).unwrap();
    assert_eq!((&asked.system, &asked.tools), (&first.system, &first.tools));
    assert_eq!(asked.messages[..first.messages.len()], first.messages[..]);
    // Nothing is kept of the conversation that was condensed,
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(h.requests().len(), requests.len());
    // and the user's next message sends the notes instead of it.
    h.send(Command::Prompt { text: "second".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    let requests = h.requests();
    let second = requests.iter().find(|ctx| user_texts(ctx).last().is_some_and(|last| last == "second")).unwrap();
    let users = user_texts(second);
    assert!(users[0].contains("NOTES") && !users.iter().any(|u| u == "first"), "{users:?}");
}

#[test]
fn a_quiet_conversation_that_is_cheap_to_send_again_just_lapses() {
    // At the default, four condensings (58 cents) against the 22 that
    // carrying it and sending it again come to.
    let h = left_alone_at_60k(4.0);
    let first = h.requests()[0].clone();
    until_refreshed(&h, &first, IDLE_REFRESHES);
    // One more period and the prompt is let go.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(refreshes_sent(&h, &first, Some(true)), IDLE_REFRESHES);
    until_answered(&h);
    let requests = h.requests();
    assert!(!requests.iter().any(asked_for_notes), "no notes were asked for");
    assert_eq!(requests.len(), 1 + refreshes_sent(&h, &first, None), "the turn's request and its refreshes");
    assert!(!h.branch().iter().any(|body| matches!(body, EntryBody::Compaction { .. })));
}

#[test]
fn a_subagents_finished_turn_is_not_kept_warm() {
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if user_texts(ctx)[0].contains("look at A") {
            reply(sink, vec![call("y1", "yield", json!({ "result": "A found" }))], StopReason::ToolUse);
        } else if results(ctx).is_empty() {
            let tasks = json!({ "context": "Survey", "blocking": true, "tasks": [{ "task": "look at A" }] });
            reply(sink, vec![call("t1", "task", tasks)], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("A is found.")], StopReason::Stop);
        }
    });
    setup.tools = Some(Box::new(|| vec![Arc::new(TaskTool::new(&[], false)) as Arc<dyn Tool>]));
    setup.keep_warm_after = Some(Duration::from_millis(40));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "survey".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    // A refresh sent while the agent's turn still ran may be on its way.
    until_answered(&h);
    let of_agent = |h: &Harness| h.requests().iter().filter(|ctx| user_texts(ctx)[0].contains("look at A")).count();
    let (requests, sent) = (h.requests(), of_agent(&h));
    assert!(sent >= 1);
    // The lead's last request is kept for the user's next message. The
    // agent's turn is over as well, but nobody writes to it again.
    let lead = |ctx: &&Context| !user_texts(ctx)[0].contains("look at A");
    let last = requests.iter().filter(lead).find(|ctx| !results(ctx).is_empty()).unwrap();
    until_refreshed(&h, last, IDLE_REFRESHES);
    assert_eq!(refreshes_sent(&h, last, Some(true)), IDLE_REFRESHES);
    assert_eq!(of_agent(&h), sent);
}

#[test]
fn a_turn_that_failed_or_was_stopped_is_not_kept_warm() {
    let quiet = |h: &Harness| {
        // A refresh sent while the turn still ran may be on its way.
        until_answered(h);
        let sent = h.requests().len();
        std::thread::sleep(Duration::from_millis(200));
        h.requests().len() == sent
    };
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if !title_reply(ctx, sink) {
            let _ = sink(StreamEvent::Done(message(Vec::new(), StopReason::Error, Some("HTTP 401: invalid x-api-key"))));
        }
    });
    setup.keep_warm_after = Some(Duration::from_millis(40));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "hello".into(), attachments: Vec::new() });
    h.until("failed", |event| matches!(event, Event::Status(Status::Failed(_))));
    assert!(quiet(&h), "a failed turn's request is not what the next one continues");

    let gate = Arc::new(Gate::default());
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if !title_reply(ctx, sink) {
            reply(sink, vec![call("c1", "read", json!({ "path": "slow.txt" }))], StopReason::ToolUse);
        }
    });
    setup.tools = Some(Box::new(move || vec![Arc::new(ReadTool { gate: Some(gate.clone()) }) as Arc<dyn Tool>]));
    setup.keep_warm_after = Some(Duration::from_millis(40));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "build it".into(), attachments: Vec::new() });
    h.until("the tool to start", |e| matches!(e, Event::ItemUpdated(Item::Tool(call)) if call.status == ToolStatus::Running));
    h.send(Command::Cancel);
    h.until_status(Status::Idle);
    assert!(quiet(&h), "a stopped turn's request is not what the next one continues");
}

#[test]
fn a_fatal_error_ends_the_turn_failed() {
    let mut h = Harness::start(Setup::new(|ctx, _opts, sink| {
        if !title_reply(ctx, sink) {
            let _ = sink(StreamEvent::Done(message(Vec::new(), StopReason::Error, Some("HTTP 401: invalid x-api-key"))));
        }
    }));
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "hello".into(), attachments: Vec::new() });
    h.until("failed", |event| matches!(event, Event::Status(Status::Failed(error)) if error.contains("401")));
    // 401 refreshes the credential once, then gives up.
    assert_eq!(*h.creds.failures.lock().unwrap(), [(7, ErrorClass::Auth)]);
    assert_eq!(h.requests().len(), 2);
}

#[test]
fn overflow_compacts_then_retries() {
    let overflowed = Arc::new(AtomicUsize::new(0));
    let once = overflowed.clone();
    let mut setup = Setup::new(move |ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let users = user_texts(ctx);
        if ctx.tools.is_empty() {
            // The summarization request.
            reply(sink, vec![text("## Goal\nSUMMARY-OF-EARLIER-TURNS")], StopReason::Stop);
        } else if users.last().is_some_and(|u| u == "third") && once.fetch_add(1, Ordering::SeqCst) == 0 {
            let error = "HTTP 400: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"prompt is too long: 250000 tokens > 200000 maximum\"}}";
            let _ = sink(StreamEvent::Done(message(Vec::new(), StopReason::Error, Some(error))));
        } else {
            reply(sink, vec![text(&format!("answer to {}", users.last().unwrap()))], StopReason::Stop);
        }
    });
    setup.config = Some(json!({ "compaction": { "keepRecentTokens": 1 } }));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    for prompt in ["first", "second", "third"] {
        h.send(Command::Prompt { text: prompt.into(), attachments: Vec::new() });
        h.until_status(Status::Done);
    }
    assert_eq!(overflowed.load(Ordering::SeqCst), 2, "the overflowing request was retried");
    let compaction = h.branch().into_iter().find_map(|body| match body {
        EntryBody::Compaction { summary, .. } => Some(summary),
        _ => None,
    });
    assert!(compaction.expect("a compaction entry").contains("SUMMARY-OF-EARLIER-TURNS"));
    // The retried request starts from the summary, not the first turn.
    let requests = h.requests();
    let retried = requests.iter().rev().find(|ctx| !ctx.tools.is_empty()).unwrap();
    let users = user_texts(retried);
    assert!(users[0].contains("SUMMARY-OF-EARLIER-TURNS"), "{users:?}");
    assert!(!users.iter().any(|u| u == "first"));
    assert_eq!(users.last().map(String::as_str), Some("third"));
    let started = h.seen.iter().position(|e| matches!(e, Event::Compaction(CompactionEvent::Started { .. }))).unwrap();
    let done = h.seen.iter().position(|e| {
        matches!(e, Event::Compaction(CompactionEvent::Done { summary, .. }) if summary.contains("SUMMARY-OF-EARLIER-TURNS"))
    });
    assert!(done.is_some_and(|done| done > started), "{:#?}", h.seen);
    assert!(!h.notices(NoticeLevel::Info).iter().any(|n| n.starts_with("Compact")));
}

#[test]
fn a_task_sets_its_agents_effort_and_the_others_think_like_the_lead() {
    let efforts = Arc::new(Mutex::new(Vec::new()));
    let seen = efforts.clone();
    let mut setup = Setup::new(move |ctx, opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let first = user_texts(ctx).first().cloned().unwrap_or_default();
        if let Some(assignment) = first.strip_prefix("Your assignment:\n\n") {
            seen.lock().unwrap().push((assignment.to_owned(), opts.effort));
            reply(sink, vec![call(&format!("y-{assignment}"), "yield", json!({ "result": "done" }))], StopReason::ToolUse);
        } else if results(ctx).is_empty() {
            let tasks = json!({ "context": "", "blocking": true, "tasks": [
                { "task": "rename", "effort": "low" },
                { "task": "design" },
            ]});
            reply(sink, vec![call("t1", "task", tasks)], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("Both done.")], StopReason::Stop);
        }
    });
    let mut thinking = model();
    thinking.thinking = Some(dove_llm::ThinkingSpec {
        mode: dove_llm::ThinkingMode::Effort,
        efforts: vec![dove_llm::Effort::Low, dove_llm::Effort::Medium, dove_llm::Effort::High, dove_llm::Effort::Max],
        budgets: None,
    });
    setup.models = vec![thinking];
    setup.config = Some(json!({ "thinking": "max", "flockThinking": "off" }));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "go".into(), attachments: Vec::new() });
    h.until_status(Status::Done);

    let mut efforts = efforts.lock().unwrap().clone();
    efforts.sort();
    assert_eq!(efforts, [("design".to_owned(), Some(dove_llm::Effort::Max)), ("rename".to_owned(), Some(dove_llm::Effort::Low))]);
}

/// A session thinking at `max` whose lead runs a flock at `medium`.
fn with_flock_thinking(mut setup: Setup) -> Setup {
    let mut thinking = model();
    thinking.thinking = Some(dove_llm::ThinkingSpec {
        mode: dove_llm::ThinkingMode::Effort,
        efforts: vec![dove_llm::Effort::Low, dove_llm::Effort::Medium, dove_llm::Effort::High, dove_llm::Effort::Max],
        budgets: None,
    });
    setup.models = vec![thinking];
    setup.config = Some(json!({ "thinking": "max", "flockThinking": "medium", "approvals": { "mode": "yolo" } }));
    setup
}

#[test]
fn a_lead_thinks_less_while_it_runs_a_flock_and_as_set_when_it_works_alone() {
    use dove_llm::Effort::{Max, Medium};
    let efforts = Arc::new(Mutex::new(Vec::new()));
    let seen = efforts.clone();
    let setup = with_flock_thinking(Setup::new(move |ctx, opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let first = user_texts(ctx).first().cloned().unwrap_or_default();
        if first.starts_with("Your assignment:") {
            seen.lock().unwrap().push(("agent", opts.effort));
            reply(sink, vec![call("y1", "yield", json!({ "result": "done" }))], StopReason::ToolUse);
            return;
        }
        let mut seen = seen.lock().unwrap();
        let step = seen.iter().filter(|(who, _)| *who == "lead").count();
        seen.push(("lead", opts.effort));
        drop(seen);
        let hand_out = |id: &str, task: &str| {
            let tasks = json!({ "context": "", "blocking": true, "tasks": [{ "task": task }] });
            vec![call(id, "task", tasks)]
        };
        match step {
            // The first job: a look around, the hand-out, the report.
            0 => reply(sink, vec![text("Looking."), call("r1", "read", json!({ "path": "notes.txt" }))], StopReason::ToolUse),
            1 => reply(sink, hand_out("t1", "rename"), StopReason::ToolUse),
            2 => reply(sink, vec![text("Renamed.")], StopReason::Stop),
            // A question: what the look would answer is dropped.
            3 => reply(sink, vec![text("A hasty answer.")], StopReason::Stop),
            4 => reply(sink, vec![text("A considered answer.")], StopReason::Stop),
            // A job given in a long conversation, handed out without a look.
            5 => reply(sink, hand_out("t2", "the others"), StopReason::ToolUse),
            _ => reply(sink, vec![text("All renamed.")], StopReason::Stop),
        }
    }));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    for prompt in ["go".to_owned(), "why?".to_owned(), format!("and the others: {}", "x".repeat(90_000))] {
        h.send(Command::Prompt { text: prompt, attachments: Vec::new() });
        h.until_status(Status::Done);
    }

    let efforts = efforts.lock().unwrap().clone();
    assert_eq!(
        efforts,
        [
            // It looks around and hands out at `medium`, and stays there
            // for the job; its agent thinks as it did at the hand-out.
            ("lead", Some(Medium)),
            ("lead", Some(Medium)),
            ("agent", Some(Medium)),
            ("lead", Some(Medium)),
            // The next prompt gets a look too (the conversation is at that
            // effort already); alone, the lead thinks as the session is set.
            ("lead", Some(Medium)),
            ("lead", Some(Max)),
            // No look in a long conversation at the session's effort. Once
            // it hands work out there, it leads that flock at `medium` too.
            ("lead", Some(Max)),
            ("agent", Some(Max)),
            ("lead", Some(Medium)),
        ]
    );
    // What stood of the looks is in the transcript like any other step, and
    // its tools ran; the answer that was dropped is nowhere.
    let shown: Vec<String> = h
        .seen
        .iter()
        .filter_map(|e| match e {
            Event::ItemAdded(Item::Assistant { text, .. }) => Some(text.clone()),
            Event::ItemAdded(Item::Tool(call)) => Some(call.title.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(shown[..3], ["Looking.", "read: notes.txt", "task"], "{shown:?}");
    assert!(!shown.iter().any(|text| text.contains("hasty")), "{shown:?}");
    let last = h.requests().into_iter().rev().find(|ctx| !is_title(ctx)).unwrap();
    assert_eq!(results(&last)[0], ("read".to_owned(), "contents of notes.txt".to_owned(), false));
}

#[test]
fn what_a_first_look_would_answer_or_change_is_decided_again_as_the_session_thinks() {
    use dove_llm::Effort::{Max, Medium};
    for changes in [false, true] {
        let efforts = Arc::new(Mutex::new(Vec::new()));
        let seen = efforts.clone();
        let setup = with_flock_thinking(Setup::new(move |ctx, opts, sink| {
            if title_reply(ctx, sink) {
                return;
            }
            seen.lock().unwrap().push(opts.effort);
            match opts.effort {
                Some(Medium) if changes => {
                    let hasty = json!({ "path": "hasty.txt", "content": "done\n" });
                    reply(sink, vec![call("w1", "write", hasty)], StopReason::ToolUse);
                },
                Some(Medium) => reply(sink, vec![text("A hasty answer.")], StopReason::Stop),
                _ => reply(sink, vec![text("A considered answer.")], StopReason::Stop),
            }
        }));
        let mut h = Harness::start(setup);
        h.until_status(Status::Idle);
        h.send(Command::Prompt { text: "why?".into(), attachments: Vec::new() });
        h.until_status(Status::Done);

        assert_eq!(*efforts.lock().unwrap(), [Some(Medium), Some(Max)]);
        // The look left nothing: not in what was shown, not in the
        // conversation, not on disk. Only its cost is counted.
        let requests: Vec<Context> = h.requests().into_iter().filter(|ctx| !is_title(ctx)).collect();
        assert_eq!(requests[0], requests[1]);
        let said: Vec<&str> = h
            .seen
            .iter()
            .filter_map(|e| match e {
                Event::ItemAdded(Item::Assistant { text, .. }) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(said.iter().all(|text| "A considered answer.".starts_with(text)), "{said:?}");
        assert!(!h.seen.iter().any(|e| matches!(e, Event::ItemAdded(Item::Tool(_)))));
        assert!(!h.cwd.join("hasty.txt").exists());
        let answers = h.branch().iter().filter(|body| matches!(body, EntryBody::Message { message: Message::Assistant(_) })).count();
        assert_eq!(answers, 1);
        let usage = h.seen.iter().rev().find_map(|e| match e {
            Event::Usage(usage) => Some(usage.clone()),
            _ => None,
        });
        assert_eq!(usage.unwrap().input_tokens, 2_000);

        // Later in a long conversation there is no first look: a request at
        // another effort would make the provider write all of it again.
        efforts.lock().unwrap().clear();
        h.send(Command::Prompt { text: "x".repeat(90_000), attachments: Vec::new() });
        h.until_status(Status::Done);
        assert_eq!(*efforts.lock().unwrap(), [Some(Max)]);
    }
}

#[test]
fn a_task_runs_two_runners_in_parallel_and_collects_their_yields() {
    let inflight = Arc::new((Mutex::new((0usize, 0usize)), Condvar::new()));
    let gauge = inflight.clone();
    let mut h = Harness::start(Setup::new(move |ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let users = user_texts(ctx);
        let first = users.first().cloned().unwrap_or_default();
        if let Some(target) = ["A", "B"].into_iter().find(|t| first.contains(&format!("look at {t}"))) {
            // A runner: its response begins (so the other one's request,
            // which shares its prompt, is let through), then it waits
            // (bounded) until both are in flight.
            let data = json!({
                "summary": format!("{target} found"),
                "files": [{ "path": format!("{target}.rs"), "note": "the code" }],
            });
            let (id, arguments) = (format!("y{target}"), json!({ "result": data }));
            let _ = sink(StreamEvent::ToolCallStart { index: 0, id: id.clone(), name: "yield".into() });
            let (lock, changed) = &*gauge;
            let mut state = lock.lock().unwrap();
            state.0 += 1;
            state.1 = state.1.max(state.0);
            changed.notify_all();
            let deadline = Instant::now() + Duration::from_secs(5);
            while state.1 < 2 && Instant::now() < deadline {
                state = changed.wait_timeout(state, Duration::from_millis(20)).unwrap().0;
            }
            state.0 -= 1;
            drop(state);
            let _ = sink(StreamEvent::ToolCallDelta { index: 0, partial_json: arguments.to_string() });
            let _ = sink(StreamEvent::Done(message(vec![call(&id, "yield", arguments)], StopReason::ToolUse, None)));
            return;
        }
        if results(ctx).is_empty() {
            let tasks = json!({
                "context": "Repo survey",
                "blocking": true,
                "tasks": [
                    { "agent": "runner", "task": "look at A" },
                    { "agent": "runner", "task": "look at B" },
                ],
            });
            reply(sink, vec![call("t1", "task", tasks)], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("Both runners reported.")], StopReason::Stop);
        }
    }));
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "survey".into(), attachments: Vec::new() });
    h.until_status(Status::Done);

    assert_eq!(inflight.0.lock().unwrap().1, 2, "both runners streamed at once");
    let requests = h.requests();
    let runner = requests.iter().find(|ctx| user_texts(ctx).first().is_some_and(|u| u.contains("look at A"))).unwrap();
    assert!(user_texts(runner)[0].starts_with("Your assignment:"));
    assert!(runner.system.iter().any(|block| block.contains("# Batch context\n") && block.contains("\n\nRepo survey")));
    let runner_tools: Vec<&str> = runner.tools.iter().map(|tool| tool.name.as_str()).collect();
    // The lead's list (shared cache), then its `yield`; `task` is refused when called.
    let lead = requests.iter().find(|ctx| user_texts(ctx).first().is_some_and(|u| u == "survey")).unwrap();
    let lead_tools: Vec<&str> = lead.tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(runner_tools[..runner_tools.len() - 1], lead_tools[..], "{runner_tools:?}");
    assert_eq!(runner_tools.last(), Some(&"yield"));

    let last = requests.last().unwrap();
    let (name, output, is_error) = &results(last)[0];
    assert_eq!((name.as_str(), *is_error), ("task", false));
    assert!(output.contains("A found") && output.contains("B found"), "{output}");

    let Some(Event::Subagents(list)) = h.seen.iter().rev().find(|e| matches!(e, Event::Subagents(_))) else {
        panic!("no subagent progress")
    };
    let names: Vec<&str> = list.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["Runner1", "Runner2"]);
    assert!(list.iter().all(|s| s.status == Status::Done && s.usage.input_tokens == 1000));
    // Nothing classifies in the fake catalog: the runners inherit the lead's model.
    assert!(list.iter().all(|s| s.model.as_deref() == Some("fake/m1") && s.role.is_none()), "{list:?}");
}

#[test]
fn rewind_drops_the_message_and_what_followed() {
    let mut h = Harness::start(Setup::new(|ctx, _opts, sink| {
        if !title_reply(ctx, sink) {
            let users = user_texts(ctx);
            reply(sink, vec![text(&format!("re: {}", users.last().unwrap()))], StopReason::Stop);
        }
    }));
    h.until_status(Status::Idle);
    for prompt in ["first", "second"] {
        h.send(Command::Prompt { text: prompt.into(), attachments: Vec::new() });
        h.until_status(Status::Done);
    }
    h.send(Command::Rewind { user_index: 1, files_undone: false });
    let rewound = h.until("rewound", |event| matches!(event, Event::Rewound { .. }));
    assert!(matches!(rewound, Event::Rewound { user_index: 1, text } if text == "second"));
    h.send(Command::Rewind { user_index: 5, files_undone: false });
    h.until("a warning", |event| matches!(event, Event::ItemAdded(Item::Notice { level: NoticeLevel::Warning, .. })));

    h.send(Command::Prompt { text: "third".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    let last = h.requests().pop().unwrap();
    assert_eq!(user_texts(&last), ["first", "third"]);
    let users: Vec<String> = h
        .branch()
        .iter()
        .filter_map(|body| match body {
            EntryBody::Message { message: Message::User(user) } => Some(own_text(&user.content)),
            _ => None,
        })
        .collect();
    assert_eq!(users, ["first", "third"]);
}

/// Rewound to its first message and sent again changed, the session is
/// titled again from what it now asks.
#[test]
fn rewinding_to_the_first_message_titles_the_session_again() {
    let titled = Arc::new(AtomicUsize::new(0));
    let titles = titled.clone();
    let mut h = Harness::start(Setup::new(move |ctx, _opts, sink| {
        if is_title(ctx) {
            let n = titles.fetch_add(1, Ordering::SeqCst) + 1;
            reply(sink, vec![text(&format!("<title>Title {n}</title>"))], StopReason::Stop);
            return;
        }
        reply(sink, vec![text("done")], StopReason::Stop);
    }));
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "Add a CHANGELOG entry and a lib.rs doc line".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    assert_eq!(h.until_title(), "Title 1");
    h.send(Command::Rewind { user_index: 0, files_undone: false });
    h.until("rewound", |event| matches!(event, Event::Rewound { .. }));
    h.send(Command::Prompt { text: "Add a CHANGELOG entry".into(), attachments: Vec::new() });
    h.until("the new title", |event| matches!(event, Event::Title(title) if title == "Title 2"));
}

#[test]
fn the_first_message_opens_with_the_project_digest_and_later_ones_dont() {
    let setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        reply(sink, vec![text("ok")], StopReason::Stop);
    });
    let mut h = Harness::start_with_files(setup, &[("Cargo.toml", "[package]\nname = \"demo\"\n"), ("src/main.rs", "fn main() {}\n")]);
    h.until_status(Status::Idle);
    for prompt in ["first", "second"] {
        h.send(Command::Prompt { text: prompt.into(), attachments: Vec::new() });
        h.until_status(Status::Done);
    }
    let requests = h.requests();
    let last = requests.iter().rfind(|ctx| !is_title(ctx)).unwrap();
    let users: Vec<&[Content]> = last
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::User(user) => Some(user.content.as_slice()),
            _ => None,
        })
        .collect();
    let texts = |content: &[Content]| -> Vec<String> {
        content.iter().filter_map(|block| if let Content::Text { text, .. } = block { Some(text.clone()) } else { None }).collect()
    };
    let first = texts(users[0]);
    assert_eq!(first.len(), 2, "{first:?}");
    assert!(first[0].starts_with(crate::prompt::digest::OPEN), "{}", first[0]);
    assert!(first[0].contains("- Cargo.toml: package demo; test: cargo test") && first[0].contains("\nsrc/ (1 entry)\n"), "{}", first[0]);
    assert_eq!(first[1], "first");
    assert_eq!(texts(users[1]), ["second"]);
    // The chat shows the user's text alone.
    let shown: Vec<String> = h
        .seen
        .iter()
        .filter_map(|event| match event {
            Event::ItemAdded(Item::User { text, .. }) => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(shown, ["first", "second"]);
}

#[test]
fn a_second_write_only_step_in_a_row_is_told_to_batch_once() {
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        match results(ctx).len() {
            done @ 0..3 => {
                let args = json!({ "path": format!("f{done}.txt"), "content": "x\n" });
                reply(sink, vec![call(&format!("w{done}"), "write", args)], StopReason::ToolUse);
            },
            _ => reply(sink, vec![text("done")], StopReason::Stop),
        }
    });
    setup.config = Some(json!({ "approvals": { "mode": "yolo" } }));
    setup.tools = Some(Box::new(|| vec![Arc::new(crate::tools::write::WriteTool) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "write three files".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    let last = h.requests().into_iter().rfind(|ctx| !is_title(ctx)).unwrap();
    let hinted: Vec<bool> = results(&last).iter().map(|(_, text, _)| text.contains("only wrote files")).collect();
    assert_eq!(hinted, [false, true, false]);
}

/// Broken JSON arguments (the Discord run's unescaped `'"'` in a 22k
/// multi-file `write`): repaired when the result fits the tool, kept so,
/// and recorded; else the files that parsed are written and the rest is
/// pointed at; else the error says where the JSON breaks.
#[test]
fn broken_call_json_is_repaired_or_salvaged_or_located() {
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let raw = match results(ctx).len() {
            0 => r##"{"files": [{"path": "a.cpp", "content": "out.push_back('"');\n"}, {"path": "b.h", "content": "#pragma once\n"}]}"##,
            1 => r#"{"files": [{"path": "c.txt", "content": "ok\n"}, {"path": "d.txt", "content": "say "hi", "there": no"}]}"#,
            2 => r#"{"path": "e.txt", "content": tru}"#,
            _ => return reply(sink, vec![text("done")], StopReason::Stop),
        };
        let done = results(ctx).len();
        reply(sink, vec![call(&format!("w{done}"), "write", Json::String(raw.into()))], StopReason::ToolUse);
    });
    setup.config = Some(json!({ "approvals": { "mode": "yolo" } }));
    setup.tools = Some(Box::new(|| vec![Arc::new(crate::tools::write::WriteTool) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "write the files".into(), attachments: Vec::new() });
    h.until_status(Status::Done);

    assert_eq!(std::fs::read_to_string(h.cwd.join("a.cpp")).unwrap(), "out.push_back('\"');\n");
    assert_eq!(std::fs::read_to_string(h.cwd.join("b.h")).unwrap(), "#pragma once\n");
    assert_eq!(std::fs::read_to_string(h.cwd.join("c.txt")).unwrap(), "ok\n");
    assert!(!h.cwd.join("d.txt").exists() && !h.cwd.join("e.txt").exists());
    let last = h.requests().into_iter().rfind(|ctx| !is_title(ctx)).unwrap();
    let results = results(&last);
    assert!(!results[0].2 && results[0].1.contains("a.cpp"), "{:?}", results[0]);
    assert!(
        results[1].1.starts_with("The call's JSON was broken: files[1] (`d.txt`) breaks (expected `,` or `}`) at character ")
            && results[1].1.contains("Wrote the 1 entry that parsed (c.txt)"),
        "{:?}",
        results[1]
    );
    let located = &results[2].1;
    assert!(results[2].2 && located.starts_with("Invalid arguments for `write`: not valid JSON (expected ident) at character "), "{located}");
    assert!(located.contains(" of 33: …") && located.contains("⟨here⟩"), "{located}");
    // The repaired call is kept repaired (the model sees what ran), and recorded.
    let kept = last.messages.iter().find_map(|message| match message {
        Message::Assistant(reply) => reply.content.iter().find_map(|block| match block {
            Content::ToolCall { id, arguments, .. } if id == "w0" => Some(arguments.clone()),
            _ => None,
        }),
        _ => None,
    });
    assert_eq!(kept.unwrap()["files"][0]["content"], "out.push_back('\"');\n");
    let records: Vec<Json> = h
        .branch()
        .into_iter()
        .filter_map(|body| match body {
            EntryBody::Custom { custom_type, data } if custom_type == "dove_args_repaired" => Some(data),
            _ => None,
        })
        .collect();
    assert_eq!(records, [json!({ "call": "w0", "tool": "write", "fixes": ["escaped a quote inside a string"] })]);
}

/// The model's turns for the rewind tests: "second" writes notes.txt.
fn rewinding_writer() -> Harness {
    let mut h = Harness::start(Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let after_result = matches!(ctx.messages.last(), Some(Message::ToolResult(_)));
        if user_texts(ctx).last().is_some_and(|last| last == "second") && !after_result {
            reply(sink, vec![call("w1", "write", json!({ "path": "notes.txt", "content": "changed" }))], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("ok")], StopReason::Stop);
        }
    }));
    h.until_status(Status::Idle);
    for prompt in ["first", "second"] {
        h.send(Command::Prompt { text: prompt.into(), attachments: Vec::new() });
        h.until_status(Status::Done);
    }
    h
}

#[test]
fn rewinding_past_an_edit_tells_the_model_the_file_stays_changed() {
    let mut h = rewinding_writer();
    h.send(Command::Rewind { user_index: 1, files_undone: false });
    h.until("rewound", |event| matches!(event, Event::Rewound { .. }));
    h.send(Command::Prompt { text: "third".into(), attachments: Vec::new() });
    h.until_status(Status::Done);

    let users = user_texts(&h.requests().pop().unwrap());
    assert_eq!(users.len(), 3, "{users:?}");
    assert_eq!((users[0].as_str(), users[2].as_str()), ("first", "third"));
    assert!(users[1].contains("notes.txt (modified)"), "{}", users[1]);
    assert!(h.branch().iter().any(|body| matches!(body, EntryBody::BranchSummary { .. })));
}

/// Retry, or Rewind with "Undo them too": the files are back as they were,
/// so nothing tells the model the dropped edits stay.
#[test]
fn rewinding_with_the_files_undone_says_nothing_of_them() {
    let mut h = rewinding_writer();
    h.send(Command::Rewind { user_index: 1, files_undone: true });
    h.until("rewound", |event| matches!(event, Event::Rewound { .. }));
    h.send(Command::Prompt { text: "third".into(), attachments: Vec::new() });
    h.until_status(Status::Done);

    let users = user_texts(&h.requests().pop().unwrap());
    assert_eq!(users, ["first", "third"]);
    assert!(!h.branch().iter().any(|body| matches!(body, EntryBody::BranchSummary { .. })));
}

#[test]
fn approvals_follow_the_mode_grants_and_the_critical_override() {
    let runs = Arc::new(AtomicUsize::new(0));
    let tool_runs = runs.clone();
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let commands = ["ls", "pwd", "rm -rf /"];
        let done = results(ctx).len();
        match commands.get(done) {
            Some(command) => {
                reply(sink, vec![call(&format!("b{done}"), "bash", json!({ "command": command }))], StopReason::ToolUse)
            },
            None => reply(sink, vec![text("done")], StopReason::Stop),
        }
    });
    setup.config = Some(json!({ "approvals": { "mode": "write" } }));
    setup.tools = Some(Box::new(move || vec![Arc::new(RunTool { runs: tool_runs.clone() }) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "run things".into(), attachments: Vec::new() });

    // `write` mode asks for exec; approve bash for the session.
    let Event::ApprovalRequested(first) = h.until("approval", |e| matches!(e, Event::ApprovalRequested(_))) else {
        unreachable!()
    };
    let kinds: Vec<ApprovalKind> = first.options.iter().map(|o| o.kind).collect();
    assert_eq!(kinds, [ApprovalKind::AllowOnce, ApprovalKind::AllowAlways, ApprovalKind::RejectOnce]);
    assert!(first.options[1].label.contains("bash"), "the session option names the tool");
    assert_eq!(first.detail.as_deref(), Some("ls"));
    h.until_status(Status::NeedsYou);
    let always = first.options[1].id.clone();
    h.send(Command::Respond { approval: first.id.clone(), option: always });

    // `pwd` runs on the grant; `rm -rf /` asks again whatever was granted.
    let Event::ApprovalRequested(critical) = h.until("critical", |e| matches!(e, Event::ApprovalRequested(_))) else {
        unreachable!()
    };
    assert!(critical.detail.as_deref().unwrap().starts_with("Deletes the filesystem root"));
    assert_eq!(critical.options.len(), 2);
    let deny = critical.options.iter().find(|o| o.kind == ApprovalKind::RejectOnce).unwrap().id.clone();
    h.send(Command::Respond { approval: critical.id.clone(), option: deny });
    h.until_status(Status::Done);

    assert_eq!(runs.load(Ordering::SeqCst), 2);
    let last = h.requests().pop().unwrap();
    let results = results(&last);
    assert_eq!(results[2], ("bash".to_owned(), crate::approval::DENIED.to_owned(), true));
}

#[test]
fn every_answer_of_a_request_reaches_the_agent() {
    use crate::permissions::rules::{self, Effect, Rule, Target};
    let runs = Arc::new(AtomicUsize::new(0));
    let tool_runs = runs.clone();
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let commands = ["npm install left-pad", "cargo bench -p x", "cargo bench -p y", "cargo bench --all", "curl https://docs.rs/x", "wget https://crates.io/y", "make deploy"];
        let done = results(ctx).len();
        match commands.get(done) {
            Some(command) => reply(sink, vec![call(&format!("c{done}"), "bash", json!({ "command": command }))], StopReason::ToolUse),
            None => reply(sink, vec![text("done")], StopReason::Stop),
        }
    });
    setup.config = Some(json!({ "approvals": { "mode": "write" } }));
    setup.tools = Some(Box::new(move || vec![Arc::new(RunTool { runs: tool_runs.clone() }) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "go".into(), attachments: Vec::new() });
    let asked = |h: &mut Harness| {
        let Event::ApprovalRequested(approval) = h.until("a request", |e| matches!(e, Event::ApprovalRequested(_))) else { unreachable!() };
        approval
    };

    // Install without scripts: the safer command runs in its place.
    let install = asked(&mut h);
    let request = install.request.as_deref().expect("a call asking permission says what it is");
    assert_eq!(request.kind, dove_agent_model::RequestKind::Install);
    let safer = request.safer.clone().expect("npm can skip its scripts");
    h.send(Command::Respond { approval: install.id.clone(), option: crate::approval::allow_with(&safer).into() });
    // Deny and say why: the agent gets the reason.
    let bench = asked(&mut h);
    h.send(Command::Respond { approval: bench.id.clone(), option: crate::approval::deny_saying("Too slow, time a test").into() });
    // Always allow at a width: the rule lands, then the call runs once and
    // the next one the rule covers asks no more.
    let again = asked(&mut h);
    crate::permissions::trust::set(&h.dir.join("agent"), &h.cwd, true).unwrap();
    rules::add(&rules::project_file(&h.cwd), Rule::new(Target::Command, Effect::Allow, vec!["cargo bench *".into()], Some("go".into()))).unwrap();
    h.send(Command::Respond { approval: again.id.clone(), option: crate::approval::ALLOW_ONCE.into() });
    // Any website, for this task only: every way of reaching the internet.
    let site = asked(&mut h);
    assert_eq!(site.request.as_deref().map(|request| request.kind), Some(dove_agent_model::RequestKind::Internet));
    h.send(Command::Respond { approval: site.id.clone(), option: crate::approval::ALLOW_ALWAYS.into() });
    // ... and nothing else: a command still asks.
    let deploy = asked(&mut h);
    h.send(Command::Respond { approval: deploy.id.clone(), option: crate::approval::REJECT_ONCE.into() });
    h.until_status(Status::Done);

    let results = results(&h.requests().pop().unwrap());
    assert_eq!(results[0].1, format!("ran {safer}"));
    assert_eq!(results[1].1, crate::approval::denied(Some("Too slow, time a test")));
    assert_eq!(results[2].1, "ran cargo bench -p y");
    assert_eq!(results[3].1, "ran cargo bench --all", "the rule allows it without asking");
    assert_eq!(results[5].1, "ran wget https://crates.io/y", "the task's internet grant covers another command's site");
    assert_eq!(results[6].1, crate::approval::DENIED, "a website for the task isn't every command");
    assert_eq!(runs.load(Ordering::SeqCst), 5);
}

/// A request quotes the words of the message making the call, never an
/// earlier reply.
#[test]
fn a_request_quotes_its_own_message_not_the_last_reply() {
    let runs = Arc::new(AtomicUsize::new(0));
    let tool_runs = runs.clone();
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let users = user_texts(ctx);
        match (users.last().map(String::as_str), results(ctx).len()) {
            (Some("ship"), 0) => reply(sink, vec![call("c0", "bash", json!({ "command": "make deploy" }))], StopReason::ToolUse),
            (Some("ship"), 1) => reply(sink, vec![text("Denied, so once more. To ship it."), call("c1", "bash", json!({ "command": "make deploy" }))], StopReason::ToolUse),
            (Some("ship"), _) => reply(sink, vec![text("done")], StopReason::Stop),
            _ => reply(sink, vec![text("Untested: there is no toolchain.")], StopReason::Stop),
        }
    });
    setup.config = Some(json!({ "approvals": { "mode": "write" } }));
    setup.tools = Some(Box::new(move || vec![Arc::new(RunTool { runs: tool_runs.clone() }) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "hello".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    h.send(Command::Prompt { text: "ship".into(), attachments: Vec::new() });
    let asked = |h: &mut Harness| {
        let Event::ApprovalRequested(approval) = h.until("a request", |e| matches!(e, Event::ApprovalRequested(_))) else { unreachable!() };
        approval
    };
    let why = |approval: &dove_agent_model::Approval| approval.request.as_deref().and_then(|request| request.why.clone());
    let bare = asked(&mut h);
    assert_eq!(why(&bare), None, "a call with no words of its own quotes nothing");
    h.send(Command::Respond { approval: bare.id.clone(), option: crate::approval::REJECT_ONCE.into() });
    let said = asked(&mut h);
    assert_eq!(why(&said).as_deref(), Some("Denied, so once more. To ship it."));
    h.send(Command::Respond { approval: said.id.clone(), option: crate::approval::REJECT_ONCE.into() });
    h.until_status(Status::Done);
}

/// An exec-tier tool that is not core (`deploy`): on demand.
struct ServiceLike {
    runs: Arc<AtomicUsize>,
}

impl Tool for ServiceLike {
    fn spec(&self) -> dove_llm::ToolSpec {
        dove_llm::ToolSpec {
            name: "deploy".into(),
            description: "Start a long-running command. More text.".into(),
            parameters: json!({ "type": "object", "properties": { "command": { "type": "string" } }, "required": ["command"] }),
            strict: false,
        }
    }

    fn tier(&self, _args: &Json) -> ToolTier {
        ToolTier { tier: Tier::Exec, override_reason: None }
    }

    fn run(&self, args: Json, _cx: &ToolCx) -> ToolOutput {
        self.runs.fetch_add(1, Ordering::SeqCst);
        text_output(format!("started {}", args["command"].as_str().unwrap_or("?")), false)
    }
}

#[test]
fn on_demand_tools_run_through_the_gateway_as_themselves() {
    let runs = Arc::new(AtomicUsize::new(0));
    let tool_runs = runs.clone();
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let steps = [
            ("tool", json!({ "name": "deploy", "args": { "command": "npm run dev" } })),
            ("tool", json!({ "name": "deploy" })),
            ("deploy", json!({ "command": "direct" })),
            ("tool", json!({ "name": "nope" })),
        ];
        let done = results(ctx).len();
        match steps.get(done) {
            Some((name, args)) => reply(sink, vec![call(&format!("g{done}"), name, args.clone())], StopReason::ToolUse),
            None => reply(sink, vec![text("done")], StopReason::Stop),
        }
    });
    setup.config = Some(json!({ "approvals": { "mode": "write" } }));
    setup.tools = Some(Box::new(move || {
        vec![Arc::new(ReadTool { gate: None }) as Arc<dyn Tool>, Arc::new(ServiceLike { runs: tool_runs.clone() })]
    }));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "start the app".into(), attachments: Vec::new() });

    // Approved as the tool it runs, titled as it, for the session.
    let Event::ApprovalRequested(first) = h.until("approval", |e| matches!(e, Event::ApprovalRequested(_))) else {
        unreachable!()
    };
    assert!(first.options[1].label.contains("deploy"), "{:?}", first.options);
    assert_eq!(first.title, "deploy: npm run dev");
    let always = first.options[1].id.clone();
    h.send(Command::Respond { approval: first.id.clone(), option: always });
    h.until_status(Status::Done);

    assert_eq!(runs.load(Ordering::SeqCst), 2, "the gateway call and the direct one ran; the incomplete one didn't");
    let requests = h.requests();
    let first_request = requests.iter().find(|ctx| !is_title(ctx)).unwrap();
    let names: Vec<&str> = first_request.tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, ["read", "tools", "tool"], "on-demand tools stay out of the request");
    assert!(first_request.system[0].contains("\n- `deploy`: Start a long-running command.\n"), "the prompt lists it");
    let last = requests.last().unwrap();
    let outcomes = results(last);
    assert_eq!(outcomes[0], ("tool".to_owned(), "started npm run dev".to_owned(), false), "the result answers the call made");
    assert!(outcomes[1].2 && outcomes[1].1.starts_with("`deploy` needs `command` in `args`. Its parameters: {"), "{:?}", outcomes[1]);
    assert_eq!(outcomes[2], ("deploy".to_owned(), "started direct".to_owned(), false), "granted for the session, by name");
    assert!(outcomes[3].2 && outcomes[3].1.contains("There is no tool `nope` for this agent. On demand: deploy, "), "{:?}", outcomes[3]);
    assert!(h.tool_items().iter().any(|item| item.title == "deploy: npm run dev" && item.status == ToolStatus::Done));
    // The item keeps the arguments of the tool it ran, not the gateway's.
    assert!(
        h.tool_items().iter().any(|item| item.input == Some(json!({ "command": "npm run dev" }))),
        "{:?}",
        h.tool_items()
    );
    // Every request lists the same tools.
    assert!(requests.iter().filter(|ctx| !is_title(ctx)).all(|ctx| ctx.tools == first_request.tools));
}

/// The model's `ask` call: a choice, several options with room for more,
/// and a written answer.
fn ask_call() -> Content {
    call("q1", "ask", json!({ "questions": [
        { "id": "color", "text": "Which color?", "options": ["red", "blue"], "other": false },
        { "id": "extras", "text": "Which extras?", "options": ["a", "b", "c"], "multiple": true },
        { "id": "name", "text": "Its name?" }
    ] }))
}

/// A session whose model asks on "pick" and answers anything else with
/// `ok: <prompt>`.
fn asking() -> Harness {
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let users = user_texts(ctx);
        if users.last().is_some_and(|u| u == "pick") && results(ctx).is_empty() {
            reply(sink, vec![ask_call()], StopReason::ToolUse);
        } else {
            reply(sink, vec![text(&format!("ok: {}", users.last().unwrap()))], StopReason::Stop);
        }
    });
    setup.tools = Some(Box::new(|| vec![Arc::new(crate::tools::ask::AskTool) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h
}

/// The next three dialogs, one per question.
fn three_questions(h: &mut Harness) -> Vec<dove_agent_model::Approval> {
    (0..3)
        .map(|_| match h.until("a question", |e| matches!(e, Event::ApprovalRequested(_))) {
            Event::ApprovalRequested(approval) => approval,
            _ => unreachable!(),
        })
        .collect()
}

#[test]
fn ask_goes_through_approvals_and_a_busy_prompt_follows_up() {
    let mut h = asking();
    h.send(Command::Prompt { text: "pick".into(), attachments: Vec::new() });
    let questions = three_questions(&mut h);
    assert_eq!(questions.iter().map(|q| q.title.as_str()).collect::<Vec<_>>(), ["Which color?", "Which extras?", "Its name?"]);
    let kinds = |at: usize| questions[at].options.iter().map(|o| o.kind).collect::<Vec<_>>();
    assert_eq!(kinds(0), [ApprovalKind::Choice, ApprovalKind::Choice, ApprovalKind::RejectOnce]);
    assert_eq!(kinds(1), [ApprovalKind::Pick, ApprovalKind::Pick, ApprovalKind::Pick, ApprovalKind::Typed, ApprovalKind::RejectOnce]);
    assert_eq!(kinds(2), [ApprovalKind::Typed, ApprovalKind::RejectOnce]);
    h.until_status(Status::NeedsYou);
    h.send(Command::Respond { approval: questions[0].id.clone(), option: questions[0].options[1].id.clone() });
    h.send(Command::Respond { approval: questions[1].id.clone(), option: dove_agent_model::ask_reply(&["2", "0"], Some("d")) });
    // Once the last dialog is answered, a prompt while the turn still runs
    // waits as a follow-up (or starts the next turn if it already ended).
    h.send(Command::Respond { approval: questions[2].id.clone(), option: dove_agent_model::ask_reply(&[], Some("Swallow")) });
    for _ in 0..3 {
        h.until("resolved", |e| matches!(e, Event::ApprovalResolved { .. }));
    }
    h.send(Command::Prompt { text: "and then?".into(), attachments: Vec::new() });
    h.until("the follow-up answer", |e| {
        matches!(e, Event::ItemAdded(Item::Assistant { text, .. }) if text.starts_with("ok: a"))
    });
    h.until_status(Status::Done);

    let requests = h.requests();
    let answered = ("ask".to_owned(), "color: blue\nextras: a, c, \"d\"\nname: \"Swallow\"".to_owned(), false);
    assert!(requests.iter().any(|ctx| results(ctx).first() == Some(&answered)), "{:?}", requests.iter().map(results).collect::<Vec<_>>());
    let last = requests.last().unwrap();
    assert_eq!(user_texts(last).last().map(String::as_str), Some("and then?"));
}

#[test]
fn a_dismissed_question_keeps_the_answers_to_the_others() {
    let mut h = asking();
    h.send(Command::Prompt { text: "pick".into(), attachments: Vec::new() });
    let questions = three_questions(&mut h);
    h.until_status(Status::NeedsYou);
    let dismiss = |at: usize| questions[at].options.iter().find(|o| o.kind == ApprovalKind::RejectOnce).unwrap().id.clone();
    h.send(Command::Respond { approval: questions[0].id.clone(), option: questions[0].options[0].id.clone() });
    h.send(Command::Respond { approval: questions[1].id.clone(), option: dismiss(1) });
    h.send(Command::Respond { approval: questions[2].id.clone(), option: dove_agent_model::ask_reply(&[], Some("Swallow")) });
    for _ in 0..3 {
        h.until("resolved", |e| matches!(e, Event::ApprovalResolved { .. }));
    }
    h.until_status(Status::Done);
    let unanswered = crate::tools::ask::UNANSWERED;
    let answered = ("ask".to_owned(), format!("color: red\nextras: {unanswered}\nname: \"Swallow\""), false);
    assert!(h.requests().iter().any(|ctx| results(ctx).first() == Some(&answered)), "{:?}", h.requests().iter().map(results).collect::<Vec<_>>());
}

#[test]
fn dismissing_every_question_says_nobody_answered() {
    let mut h = asking();
    h.send(Command::Prompt { text: "pick".into(), attachments: Vec::new() });
    let questions = three_questions(&mut h);
    h.until_status(Status::NeedsYou);
    for question in &questions {
        let dismiss = question.options.iter().find(|o| o.kind == ApprovalKind::RejectOnce).unwrap().id.clone();
        h.send(Command::Respond { approval: question.id.clone(), option: dismiss });
    }
    h.until_status(Status::Done);
    let dismissed = ("ask".to_owned(), crate::tools::ask::DISMISSED.to_owned(), false);
    assert!(h.requests().iter().any(|ctx| results(ctx).first() == Some(&dismissed)));
}

#[test]
fn a_steer_while_asked_keeps_the_answers_given() {
    let mut h = asking();
    h.send(Command::Prompt { text: "pick".into(), attachments: Vec::new() });
    let questions = three_questions(&mut h);
    h.until_status(Status::NeedsYou);
    h.send(Command::Respond { approval: questions[0].id.clone(), option: questions[0].options[1].id.clone() });
    h.until("resolved", |e| matches!(e, Event::ApprovalResolved { .. }));
    h.send(Command::Steer { text: "go on".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    let unanswered = crate::tools::ask::UNANSWERED;
    let kept = ("ask".to_owned(), format!("color: blue\nextras: {unanswered}\nname: {unanswered}"), false);
    assert!(h.requests().iter().any(|ctx| results(ctx).first() == Some(&kept)), "{:?}", h.requests().iter().map(results).collect::<Vec<_>>());
}

fn claude(id: &str) -> Model {
    Model { id: id.into(), name: id.into(), ..model() }
}

/// A lead that sends a runner, a worker and a worker with `role: reviewer`;
/// the subagents yield at once. Returns the last subagent list and the
/// lead's first request.
fn run_flock(config: Option<Json>, overrides: Overrides) -> (Vec<dove_agent_model::Subagent>, Context) {
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let first = user_texts(ctx).first().cloned().unwrap_or_default();
        if first.starts_with("Your assignment:") {
            let data = if first.contains("look") { json!({ "summary": "s", "files": [] }) } else { json!("built") };
            reply(sink, vec![call("y", "yield", json!({ "result": data }))], StopReason::ToolUse);
        } else if results(ctx).is_empty() {
            let tasks = json!({
                "context": "c",
                "tasks": [
                    { "agent": "runner", "task": "look" },
                    { "task": "build" },
                    { "task": "judge", "role": "reviewer" },
                ],
            });
            reply(sink, vec![call("t1", "task", tasks)], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("ok")], StopReason::Stop);
        }
    });
    setup.models = vec![claude("claude-haiku-5-5"), claude("claude-opus-5-5"), claude("claude-sonnet-5-5")];
    setup.config = config;
    setup.overrides = overrides;
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "go".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    let Some(Event::Subagents(list)) = h.seen.iter().rev().find(|e| matches!(e, Event::Subagents(_))).cloned() else {
        panic!("no subagents")
    };
    let lead = h.requests().into_iter().find(|ctx| user_texts(ctx).first().is_some_and(|u| u == "go")).unwrap();
    (list, lead)
}

fn routed(list: &[dove_agent_model::Subagent]) -> Vec<(&str, Option<&str>, Option<&str>)> {
    list.iter().map(|s| (s.name.as_str(), s.role.as_deref(), s.model.as_deref())).collect()
}

#[test]
fn inherit_is_the_default_every_agent_runs_on_the_leads_model() {
    let (list, lead) = run_flock(None, Overrides::default());
    let opus = Some("fake/claude-opus-5-5");
    assert_eq!(routed(&list), [("Runner1", None, opus), ("Worker2", None, opus), ("Worker3", None, opus)]);
    let system = lead.system.join("\n");
    let (agents, models) = (crate::prompt::system::AGENTS, crate::prompt::system::MODELS);
    assert!(system.contains(agents) && !system.contains(models), "inherit never mentions models");
    assert!(!lead.tools.iter().find(|t| t.name == "task").unwrap().description.contains("`role` / `model`"));
}

#[test]
fn a_configured_role_wins_over_inheritance() {
    let config = json!({ "roles": { "runner": "fake/claude-haiku-5-5", "reviewer": "fake/claude-sonnet-5-5" } });
    let (list, _) = run_flock(Some(config), Overrides::default());
    assert_eq!(
        routed(&list),
        [
            ("Runner1", Some("runner"), Some("fake/claude-haiku-5-5")),
            ("Worker2", None, Some("fake/claude-opus-5-5")),
            ("Worker3", Some("reviewer"), Some("fake/claude-sonnet-5-5")),
        ]
    );
}

#[test]
fn mixed_routing_uses_the_tiers_and_tells_the_lead() {
    let overrides = Overrides { routing: Some(Routing::Mixed), ..Overrides::default() };
    let (list, lead) = run_flock(None, overrides);
    assert_eq!(
        routed(&list),
        [
            ("Runner1", Some("runner"), Some("fake/claude-haiku-5-5")),
            ("Worker2", Some("worker"), Some("fake/claude-sonnet-5-5")),
            ("Worker3", Some("reviewer"), Some("fake/claude-opus-5-5")),
        ]
    );
    let system = lead.system.join("\n");
    assert!(system.contains(
        "lead = fake/claude-opus-5-5, worker = fake/claude-sonnet-5-5, runner = fake/claude-haiku-5-5, reviewer = fake/claude-opus-5-5."
    ), "{system}");
    // `routing` in config.json does the same as the override.
    let (list, _) = run_flock(Some(json!({ "routing": "mixed" })), Overrides::default());
    assert_eq!(list[1].model.as_deref(), Some("fake/claude-sonnet-5-5"));
}

#[test]
fn max_turns_ends_the_turn() {
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let n = results(ctx).len();
        reply(sink, vec![call(&format!("r{n}"), "read", json!({ "path": "a.txt" }))], StopReason::ToolUse);
    });
    setup.overrides = Overrides { max_turns: Some(2), ..Overrides::default() };
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "loop".into(), attachments: Vec::new() });
    let Event::Status(Status::Failed(error)) = h.until("failed", |e| matches!(e, Event::Status(Status::Failed(_)))) else {
        unreachable!()
    };
    assert_eq!(&*error, "Stopped after 2 turns (the max-turns limit).");
    assert_eq!(h.requests().len(), 2);
}

fn tool_json(ctx: &Context) -> Vec<String> {
    ctx.tools.iter().map(|tool| serde_json::to_string(tool).unwrap()).collect()
}

#[test]
fn the_prefix_stays_frozen_and_late_mcp_servers_are_announced() {
    use crate::mcp::{
        McpHub,
        tests::{HttpServer, named_remote},
    };
    let alpha = HttpServer::start();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let beta_url = format!("http://127.0.0.1:{port}/mcp");
    let hub = McpHub::start(vec![named_remote("alpha", &alpha.url), named_remote("beta", &beta_url)], vec![], None);

    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let texts = user_texts(ctx);
        let first = texts.first().cloned().unwrap_or_default();
        if first.starts_with("Your assignment:") {
            reply(sink, vec![call("y", "yield", json!({ "result": { "summary": "s", "files": [] } }))], StopReason::ToolUse);
        } else if texts.last().is_some_and(|t| t == "spawn") && results(ctx).is_empty() {
            let tasks = json!({
                "context": "c",
                "blocking": true,
                "tasks": [{ "agent": "runner", "task": "look" }, { "task": "build" }],
            });
            reply(sink, vec![call("t1", "task", tasks)], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("ok")], StopReason::Stop);
        }
    });
    setup.mcp = Some(hub.clone());
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "one".into(), attachments: Vec::new() });
    h.until_status(Status::Done);

    // beta comes up after the freeze.
    let beta = HttpServer::serve(None, port);
    hub.reconnect("beta");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !hub.statuses().iter().any(|(name, status)| name == "beta" && *status == crate::mcp::McpStatus::Connected) {
        assert!(Instant::now() < deadline, "beta never connected: {:?}", hub.statuses());
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(300));
    h.send(Command::Prompt { text: "two".into(), attachments: Vec::new() });
    h.until_status(Status::Done);

    let requests = h.requests();
    let first = &requests[0];
    let second = requests.iter().find(|ctx| user_texts(ctx).iter().any(|t| t == "two")).unwrap();
    assert_eq!(first.system, second.system, "the system prompt never changes");
    assert_eq!(tool_json(first), tool_json(second), "nor does the tool list");
    let names: Vec<&str> = first.tools.iter().map(|tool| tool.name.as_str()).collect();
    assert!(names.contains(&"mcp__alpha_increment") && names.contains(&"mcp_call"), "{names:?}");
    assert!(!names.iter().any(|name| name.starts_with("mcp__beta")), "{names:?}");
    let note = user_texts(second).into_iter().find(|t| t.contains("MCP server `beta` connected after this session started"));
    assert!(note.is_some_and(|note| note.contains("mcp__beta_increment")), "{:?}", user_texts(second));

    // Workers list the same MCP set (the cache is shared); a definition with
    // `mcp: false` has them listed but refused when called.
    h.send(Command::Prompt { text: "spawn".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    let requests = h.requests();
    let child = |task: &str| {
        requests.iter().find(|ctx| user_texts(ctx).first().is_some_and(|u| u.starts_with("Your assignment:") && u.ends_with(task))).unwrap()
    };
    let mcp_json = |ctx: &Context| -> Vec<String> {
        ctx.tools.iter().filter(|tool| tool.name.starts_with("mcp_")).map(|tool| serde_json::to_string(tool).unwrap()).collect()
    };
    assert_eq!(mcp_json(child("look")), mcp_json(first), "the runner lists them too");
    assert_eq!(mcp_json(child("build")), mcp_json(first), "a worker gets the lead's frozen MCP set");
    drop(h);
    hub.shutdown(Duration::from_secs(3));
    drop((alpha, beta));
}

#[test]
fn approval_rules_for_mcp_tools_apply_through_the_gateway() {
    use crate::mcp::{
        McpHub,
        tests::{HttpServer, named_remote},
    };
    let alpha = HttpServer::start();
    let hub = McpHub::start(vec![named_remote("alpha", &alpha.url)], vec![], None);
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let steps = [
            ("mcp_call", json!({ "name": "mcp__alpha_increment", "arguments": {} })),
            ("mcp__alpha_increment", json!({})),
            ("mcp_call", json!({ "name": "alpha_get" })),
            ("mcp__alpha_get", json!({})),
        ];
        let done = results(ctx).len();
        match steps.get(done) {
            Some((name, args)) => reply(sink, vec![call(&format!("c{done}"), name, args.clone())], StopReason::ToolUse),
            None => reply(sink, vec![text("done")], StopReason::Stop),
        }
    });
    setup.config = Some(json!({ "approvals": { "mode": "yolo", "tools": {
        "mcp__alpha_increment": "deny", "mcp__alpha_get": "ask"
    } } }));
    setup.mcp = Some(hub.clone());
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "go".into(), attachments: Vec::new() });

    // The gateway call to `mcp__alpha_get` asks, named after its target.
    let Event::ApprovalRequested(asked) = h.until("approval", |e| matches!(e, Event::ApprovalRequested(_))) else {
        unreachable!()
    };
    let always = asked.options.iter().find(|o| o.kind == ApprovalKind::AllowAlways).unwrap();
    assert!(always.label.contains("mcp__alpha_get"), "{}", always.label);
    h.send(Command::Respond { approval: asked.id.clone(), option: always.id.clone() });
    h.until_status(Status::Done);

    let last = h.requests().pop().unwrap();
    let outcomes = results(&last);
    assert!(outcomes[0].2 && outcomes[0].1.contains("denied"), "deny applies through mcp_call: {outcomes:?}");
    assert!(outcomes[1].2 && outcomes[1].1.contains("denied"), "and directly: {outcomes:?}");
    assert_eq!((outcomes[2].1.as_str(), outcomes[2].2), ("0", false));
    assert_eq!((outcomes[3].1.as_str(), outcomes[3].2), ("0", false), "the session grant covers the direct call");
    let approvals = h.seen.iter().filter(|e| matches!(e, Event::ApprovalRequested(_))).count();
    assert_eq!(approvals, 1);

    // The transcript titles a gateway call after its target, like the direct one.
    let mut finals: Vec<dove_agent_model::ToolCall> = Vec::new();
    for item in h.tool_items() {
        match finals.iter_mut().find(|known| known.id == item.id) {
            Some(known) => *known = item,
            None => finals.push(item),
        }
    }
    let titles: Vec<&str> = finals.iter().map(|item| item.title.as_str()).collect();
    assert_eq!(titles, ["mcp__alpha_increment", "mcp__alpha_increment", "mcp__alpha_get", "mcp__alpha_get"]);
    drop(h);
    hub.shutdown(Duration::from_secs(3));
    drop(alpha);
}

#[test]
fn a_server_that_stops_answering_is_said_once_until_it_answers_again() {
    use crate::mcp::{
        McpHub, McpStatus,
        tests::{Scratch, stdio},
    };
    // It lists its tools and exits; started again, it dies at start.
    let scratch = Scratch::new("dropped");
    let hub = McpHub::start(vec![stdio("test", &scratch, "fragile")], vec![], None);
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        reply(sink, vec![text("ok")], StopReason::Stop);
    });
    setup.mcp = Some(hub.clone());
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    let down = |hub: &McpHub| hub.statuses().iter().any(|(name, status)| name == "test" && matches!(status, McpStatus::Disconnected(_)));
    let deadline = Instant::now() + Duration::from_secs(20);
    while !down(&hub) {
        assert!(Instant::now() < deadline, "it never dropped: {:?}", hub.statuses());
        std::thread::sleep(Duration::from_millis(20));
    }
    // Trying it again fails anew: still the one notice.
    hub.reconnect("test");
    while scratch.spawns() < 2 || !down(&hub) {
        assert!(Instant::now() < deadline, "it never dropped again: {:?}", hub.statuses());
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(300));
    h.send(Command::Prompt { text: "go".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    let said: Vec<String> = h.notices(NoticeLevel::Warning).into_iter().filter(|text| text.starts_with("MCP server `test` stopped answering: ")).collect();
    assert_eq!(said.len(), 1, "{said:?}");
    drop(h);
    hub.shutdown(Duration::from_secs(3));
}

#[test]
fn config_changes_apply_to_the_running_session_at_the_next_turn() {
    let efforts = Arc::new(Mutex::new(Vec::new()));
    let seen_efforts = efforts.clone();
    let runs = Arc::new(AtomicUsize::new(0));
    let tool_runs = runs.clone();
    let mut setup = Setup::new(move |ctx, opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        seen_efforts.lock().unwrap().push(opts.effort);
        let last_user = user_texts(ctx).last().cloned().unwrap_or_default();
        // One bash call per prompt, then an answer.
        let answered = matches!(ctx.messages.last(), Some(Message::ToolResult(_)));
        if answered {
            reply(sink, vec![text("done")], StopReason::Stop);
        } else {
            reply(sink, vec![call(&format!("b-{last_user}"), "bash", json!({ "command": "ls" }))], StopReason::ToolUse);
        }
    });
    let mut thinking = model();
    thinking.thinking = Some(dove_llm::ThinkingSpec {
        mode: dove_llm::ThinkingMode::Effort,
        efforts: vec![dove_llm::Effort::Minimal, dove_llm::Effort::Low, dove_llm::Effort::Medium, dove_llm::Effort::High, dove_llm::Effort::XHigh, dove_llm::Effort::Max],
        budgets: None,
    });
    setup.models = vec![thinking];
    setup.config = Some(json!({ "approvals": { "mode": "yolo" }, "thinking": "high" }));
    setup.tools = Some(Box::new(move || vec![Arc::new(RunTool { runs: tool_runs.clone() }) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "one".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    assert_eq!(runs.load(Ordering::SeqCst), 1, "yolo: no approval");

    // The user edits config.json while the session runs.
    std::thread::sleep(Duration::from_millis(20));
    let config = json!({ "approvals": { "mode": "yolo", "tools": { "bash": "ask" } }, "thinking": "low" });
    std::fs::write(h.dir.join("agent").join("config.json"), config.to_string()).unwrap();
    h.send(Command::Prompt { text: "two".into(), attachments: Vec::new() });
    let Event::ApprovalRequested(asked) = h.until("approval", |e| matches!(e, Event::ApprovalRequested(_))) else {
        unreachable!()
    };
    assert_eq!(asked.detail.as_deref(), Some("ls"));
    let deny = asked.options.iter().find(|o| o.kind == ApprovalKind::RejectOnce).unwrap().id.clone();
    h.send(Command::Respond { approval: asked.id.clone(), option: deny });
    h.until_status(Status::Done);
    assert_eq!(runs.load(Ordering::SeqCst), 1, "the new rule asked, and the call was denied");

    let so_far = efforts.lock().unwrap().clone();
    assert_eq!(so_far.first(), Some(&Some(dove_llm::Effort::High)));
    assert_eq!(so_far.last(), Some(&Some(dove_llm::Effort::Low)), "thinking from config.json applies from the next request");

    // A level the session picked itself wins over config.json.
    h.send(Command::SetThinking { level: Some("medium".into()) });
    std::thread::sleep(Duration::from_millis(20));
    let config = json!({ "approvals": { "mode": "yolo" }, "thinking": "max" });
    std::fs::write(h.dir.join("agent").join("config.json"), config.to_string()).unwrap();
    h.send(Command::Prompt { text: "three".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    assert_eq!(runs.load(Ordering::SeqCst), 2, "the ask rule is gone again");
    assert_eq!(h.provider.requests.lock().unwrap().len(), 6);
    let requests = h.requests();
    assert!(requests.windows(2).all(|pair| pair[0].system == pair[1].system && tool_json(&pair[0]) == tool_json(&pair[1])),
        "config changes never touch the prompt prefix");
    assert_eq!(efforts.lock().unwrap().last(), Some(&Some(dove_llm::Effort::Medium)), "SetThinking outranks config.json");
}

fn tiny_png(width: u32, height: u32) -> Vec<u8> {
    crate::tools::image::tests::tiny_png(width, height)
}

fn has_image(message: &Message) -> bool {
    let content = match message {
        Message::User(user) => &user.content,
        Message::ToolResult(result) => &result.content,
        Message::Assistant(_) => return false,
    };
    content.iter().any(|block| matches!(block, Content::Image { mime_type, .. } if mime_type == "image/png"))
}

#[test]
fn an_image_attachment_reaches_the_request_as_an_image_block() {
    let mut h = Harness::start(Setup::new(|ctx, _opts, sink| {
        if !title_reply(ctx, sink) {
            reply(sink, vec![text("A red square.")], StopReason::Stop);
        }
    }));
    h.until_status(Status::Idle);
    let shot = h.cwd.join("shot.png");
    std::fs::write(&shot, tiny_png(3, 3)).unwrap();
    let notes = h.cwd.join("notes.md");
    std::fs::write(&notes, "# notes").unwrap();
    let attachments = vec![Attachment::from_path(&shot), Attachment::from_path(&notes)];
    h.send(Command::Prompt { text: "What is this?".into(), attachments: attachments.clone() });
    h.until_status(Status::Done);

    let request = h.requests().pop().unwrap();
    let Some(Message::User(user)) = request.messages.iter().rev().find(|m| matches!(m, Message::User(_))) else {
        panic!("no user message")
    };
    assert!(has_image(&Message::User(user.clone())), "{:?}", user.content);
    let texts = own_text(&user.content);
    assert!(texts.starts_with("What is this?"), "{texts}");
    assert!(texts.contains(&format!("[Attached file: {}]", notes.display())), "{texts}");
    // The UI gets the text and the attachments, not the markers.
    assert!(h.seen.iter().any(|e| matches!(e,
        Event::ItemAdded(Item::User { text, attachments: shown, .. }) if text == "What is this?" && *shown == attachments)));
    // And a resumed transcript gets them back.
    let (text, replayed) = crate::agent_loop::split_user_content(&user.content);
    assert_eq!((text.as_str(), replayed), ("What is this?", attachments));
}

#[test]
fn a_prompt_while_busy_runs_after_the_turn_without_interrupting() {
    let gate = Arc::new(Gate::default());
    let runs = Arc::new(AtomicUsize::new(0));
    let (tool_gate, tool_runs) = (gate.clone(), runs.clone());
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let last = user_texts(ctx).pop().unwrap_or_default();
        if last == "go" && results(ctx).is_empty() {
            reply(
                sink,
                vec![call("c1", "read", json!({ "path": "slow.txt" })), call("c2", "bash", json!({ "command": "ls" }))],
                StopReason::ToolUse,
            );
        } else {
            reply(sink, vec![text(&format!("done with {last}"))], StopReason::Stop);
        }
    });
    setup.config = Some(json!({ "approvals": { "mode": "yolo" } }));
    setup.tools = Some(Box::new(move || {
        vec![
            Arc::new(ReadTool { gate: Some(tool_gate.clone()) }) as Arc<dyn Tool>,
            Arc::new(RunTool { runs: tool_runs.clone() }),
        ]
    }));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "go".into(), attachments: Vec::new() });
    h.until("read running", |event| {
        matches!(event, Event::ItemUpdated(Item::Tool(call)) if call.status == ToolStatus::Running && call.title == "read: slow.txt")
    });
    h.send(Command::Prompt { text: "and then this".into(), attachments: Vec::new() });
    std::thread::sleep(Duration::from_millis(100));
    gate.open();
    h.until("the follow-up", |e| matches!(e, Event::ItemAdded(Item::User { text, .. }) if text == "and then this"));
    h.until_status(Status::Done);

    assert_eq!(runs.load(Ordering::SeqCst), 1, "the queued prompt skipped nothing");
    let requests = h.requests();
    assert_eq!(requests.len(), 3);
    // The turn finished on its own first: the batch's results, no prompt.
    assert_eq!(user_texts(&requests[1]), ["go"]);
    assert!(results(&requests[1]).iter().all(|(_, _, error)| !error));
    // Then the follow-up ran as a turn of its own.
    assert_eq!(user_texts(&requests[2]), ["go", "and then this"]);
    let first_done = h.seen.iter().position(|e| matches!(e, Event::Status(Status::Done))).unwrap();
    let follow_up = h.seen.iter().position(|e| {
        matches!(e, Event::ItemAdded(Item::User { text, .. }) if text == "and then this")
    });
    assert!(follow_up.is_some_and(|at| at > first_done), "the turn ended before the follow-up started");
}

#[test]
fn show_image_emits_an_image_item() {
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if results(ctx).is_empty() {
            reply(sink, vec![call("c1", "show_image", json!({ "path": "chart.png", "caption": "Latency" }))], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("There it is.")], StopReason::Stop);
        }
    });
    setup.tools = Some(Box::new(|| vec![Arc::new(crate::tools::show_image::ShowImageTool) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    std::fs::write(h.cwd.join("chart.png"), tiny_png(5, 4)).unwrap();
    h.send(Command::Prompt { text: "show me".into(), attachments: Vec::new() });
    let Event::ItemAdded(Item::Image { path, caption, width, height, source, .. }) =
        h.until("the image", |e| matches!(e, Event::ItemAdded(Item::Image { .. })))
    else {
        unreachable!()
    };
    assert_eq!((width, height, source, caption.as_deref()), (5, 4, ImageSource::File, Some("Latency")));
    assert!(path.ends_with("chart.png"));
    h.until_status(Status::Done);
    // Shown, not sent: the model only reads that it was shown.
    assert!(!h.requests().iter().flat_map(|ctx| ctx.messages.iter()).any(has_image));
    // Saved for a resumed transcript.
    assert!(h.branch().iter().any(|body| matches!(body, EntryBody::Custom { custom_type, .. } if custom_type == "dove_image")));
}

/// Whether `ctx` asks the conversation for its notes in place.
fn asked_for_notes(ctx: &Context) -> bool {
    user_texts(ctx).last().is_some_and(|last| last == crate::session::COMPACTION_IN_PLACE_PROMPT.trim())
}

#[test]
fn compact_reports_started_and_done_with_before_and_after() {
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if asked_for_notes(ctx) {
            reply(sink, vec![text("## Goal\nNOTES-WRITTEN-IN-PLACE")], StopReason::Stop);
        } else {
            let last = user_texts(ctx).pop().unwrap_or_default();
            reply(sink, vec![text(&format!("answer to {last} {}", "x".repeat(400)))], StopReason::Stop);
        }
    });
    setup.config = Some(json!({ "compaction": { "keepRecentTokens": 1 } }));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    for prompt in ["first", "second", "third"] {
        h.send(Command::Prompt { text: prompt.into(), attachments: Vec::new() });
        h.until_status(Status::Done);
    }
    let usage = h.seen.iter().rev().find_map(|e| match e {
        Event::Usage(usage) => Some(usage.clone()),
        _ => None,
    });
    let usage = usage.unwrap();
    assert_eq!(usage.context_window, Some(100_000));
    assert_eq!(usage.context_tokens, Some(1_200));
    let breakdown = usage.context_breakdown.unwrap();
    assert_eq!(breakdown.system + breakdown.conversation + breakdown.files, 1_200);
    assert!(usage.compact_at.is_some_and(|at| at > 0.5 && at < 1.0), "{:?}", usage.compact_at);

    h.send(Command::Compact);
    let Event::Compaction(CompactionEvent::Started { turns }) =
        h.until("started", |e| matches!(e, Event::Compaction(CompactionEvent::Started { .. })))
    else {
        unreachable!()
    };
    assert!(turns >= 2, "{turns}");
    let Event::Compaction(CompactionEvent::Done { before, after, kept_turns, summary }) =
        h.until("done", |e| matches!(e, Event::Compaction(CompactionEvent::Done { .. } | CompactionEvent::Failed { .. })))
    else {
        panic!("compaction failed: {:#?}", h.seen.last())
    };
    assert!(summary.contains("NOTES-WRITTEN-IN-PLACE"));
    // How far the notes are went out while they were written, counting the
    // messages they condense.
    let progress = h.seen.iter().find_map(|e| match e {
        Event::Compaction(CompactionEvent::Progress { messages, expected, .. }) => Some((*messages, *expected)),
        _ => None,
    });
    assert!(progress.is_some_and(|(messages, expected)| messages >= turns && expected > 0), "{progress:?}");
    // The notes were asked for at the end of the conversation's own
    // request (same system, same tools, same messages before it), which is
    // what lets the provider read it from its cache; and they are paid for.
    let requests = h.requests();
    let asked = requests.iter().find(|ctx| asked_for_notes(ctx)).unwrap();
    let third = requests.iter().find(|ctx| user_texts(ctx).last().is_some_and(|last| last == "third")).unwrap();
    assert_eq!((&asked.system, &asked.tools), (&third.system, &third.tools));
    assert_eq!(asked.messages[..third.messages.len()], third.messages[..]);
    assert_eq!(asked.messages.len(), third.messages.len() + 2, "the answer to `third`, then the request for notes");
    // Before: the reported context; after: the summary, the kept tail and
    // the system prompt, estimated.
    assert!(before >= 1_200 && after > 0, "{before} → {after}");
    assert!(turns + kept_turns <= 3 && kept_turns <= 1, "{turns} + {kept_turns}");
    h.until_status(Status::Done);
    assert!(h.branch().iter().any(|body| matches!(body, EntryBody::Compaction { .. })));
    let after_usage = h.seen.iter().rev().find_map(|e| match e {
        Event::Usage(usage) => Some(usage.clone()),
        _ => None,
    });
    assert_eq!(after_usage.unwrap().input_tokens, usage.input_tokens + 1_000, "the notes request counts");

    // Nothing left to summarize: said so, not silently ignored.
    h.send(Command::Compact);
    h.until("nothing to compact", |e| matches!(e, Event::Compaction(CompactionEvent::Failed { .. })));
}

#[test]
fn notes_that_are_no_use_are_replaced_by_a_retelling() {
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if asked_for_notes(ctx) {
            // It went on with the work instead of writing notes.
            reply(sink, vec![text("Let me look."), call("c9", "read", json!({ "path": "a.txt" }))], StopReason::ToolUse);
        } else if ctx.tools.is_empty() {
            reply(sink, vec![text("## Goal\nSUMMARY-OF-EARLIER-TURNS")], StopReason::Stop);
        } else {
            let last = user_texts(ctx).pop().unwrap_or_default();
            reply(sink, vec![text(&format!("answer to {last} {}", "x".repeat(400)))], StopReason::Stop);
        }
    });
    setup.config = Some(json!({ "compaction": { "keepRecentTokens": 1 } }));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    for prompt in ["first", "second", "third"] {
        h.send(Command::Prompt { text: prompt.into(), attachments: Vec::new() });
        h.until_status(Status::Done);
    }
    h.send(Command::Compact);
    let Event::Compaction(CompactionEvent::Done { summary, .. }) = h.until("done", |e| {
        matches!(e, Event::Compaction(CompactionEvent::Done { .. } | CompactionEvent::Failed { .. }))
    }) else {
        panic!("compaction failed: {:#?}", h.seen.last())
    };
    assert!(summary.contains("SUMMARY-OF-EARLIER-TURNS"), "{summary}");
    // The tool call of the useless reply never ran and never joined the conversation.
    assert!(h.tool_items().is_empty());
    assert!(!h.branch().iter().any(|body| matches!(body, EntryBody::Message { message: Message::ToolResult(_) })));
}

/// Whether a session of two 60k-token requests (the window's own trigger
/// is at 85k) compacts before the second one, with `carry_factor` set.
fn compacts_early(carry_factor: f64) -> bool {
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if asked_for_notes(ctx) {
            reply(sink, vec![text("## Goal\nNOTES")], StopReason::Stop);
            return;
        }
        let _ = sink(StreamEvent::TextDelta { index: 0, delta: "ok".into() });
        let mut answer = message(vec![text("ok")], StopReason::Stop, None);
        answer.usage.input = 60_000;
        let _ = sink(StreamEvent::Done(answer));
    });
    setup.config = Some(json!({ "compaction": { "keepRecentTokens": 1, "carryFactor": carry_factor } }));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    for prompt in ["first", "second"] {
        h.send(Command::Prompt { text: prompt.into(), attachments: Vec::new() });
        h.until_status(Status::Done);
    }
    h.branch().iter().any(|body| matches!(body, EntryBody::Compaction { .. }))
}

#[test]
fn a_session_compacts_once_carrying_it_has_cost_more_than_compacting() {
    // The first request carried 54k tokens beyond what a compaction would
    // leave: 1.6 cents at this model's prices. Compacting 60k costs 16
    // cents (reading it, the notes, caching what is left).
    assert!(compacts_early(0.05), "1.6 cents carried against 0.05 × 16");
    assert!(!compacts_early(4.0), "the default waits until carrying has cost four compactions");
}

/// Whether a session of 60k-token requests has compacted by its fourth,
/// when the provider read the conversation from its cache for the third
/// (`warm`) or had let go of it and was sent it again.
fn compacts_by_the_fourth_request(warm: bool) -> bool {
    let sent = Arc::new(AtomicUsize::new(0));
    let count = sent.clone();
    let mut setup = Setup::new(move |ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if asked_for_notes(ctx) {
            reply(sink, vec![text("## Goal\nNOTES")], StopReason::Stop);
            return;
        }
        let _ = sink(StreamEvent::TextDelta { index: 0, delta: "ok".into() });
        let mut answer = message(vec![text("ok")], StopReason::Stop, None);
        let read = match count.fetch_add(1, Ordering::SeqCst) {
            0 => 0,
            2 if !warm => 0,
            _ => 59_000,
        };
        answer.usage = Usage { cache_read: read, cache_write: 60_000 - read, output: 200, ..Usage::default() };
        let _ = sink(StreamEvent::Done(answer));
    });
    setup.config = Some(json!({ "compaction": { "keepRecentTokens": 1, "carryFactor": 1.0 } }));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    for prompt in ["first", "second", "third", "fourth"] {
        h.send(Command::Prompt { text: prompt.into(), attachments: Vec::new() });
        h.until_status(Status::Done);
    }
    h.branch().iter().any(|body| matches!(body, EntryBody::Compaction { .. }))
}

#[test]
fn a_conversation_sent_again_after_a_pause_counts_as_carried() {
    // Three requests that read the conversation from the cache carry 54k
    // tokens for 1.6 cents each: 5 cents against the 16 a compaction costs.
    assert!(!compacts_by_the_fourth_request(true));
    // After a pause the cache has let go: the third request writes those
    // 54k again for 20 cents, more than compacting would have cost.
    assert!(compacts_by_the_fourth_request(false));
}

/// A host tool like dove's `screenshot`: writes a PNG under the agent
/// directory and returns it.
struct FakeScreenshot;

impl crate::tools::HostTool for FakeScreenshot {
    fn name(&self) -> &str {
        "screenshot"
    }

    fn description(&self) -> &str {
        "Capture dove's window"
    }

    fn parameters(&self) -> Json {
        json!({ "type": "object", "properties": { "target": { "type": "string" } } })
    }

    fn run(&self, args: Json, cx: &ToolCx) -> ToolOutput {
        let dir = cx.agent_dir.join("screenshots");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shot.png");
        std::fs::write(&path, tiny_png(8, 6)).unwrap();
        let caption = args["target"].as_str().map(str::to_owned);
        crate::tools::image_output(&path, caption, ImageSource::Screenshot)
    }
}

#[test]
fn a_host_tool_runs_and_its_image_shows_as_a_screenshot() {
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if results(ctx).is_empty() {
            // Offered on demand: named in the prompt, run by its own name.
            assert!(ctx.system[0].contains("- `screenshot`: "), "the host tool is offered");
            reply(sink, vec![call("c1", "screenshot", json!({ "target": "window" }))], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("The window looks fine.")], StopReason::Stop);
        }
    });
    setup.overrides = Overrides { host_tools: vec![Arc::new(FakeScreenshot)], ..Overrides::default() };
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "how does it look?".into(), attachments: Vec::new() });
    let Event::ItemAdded(Item::Image { path, source, width, caption, .. }) =
        h.until("the screenshot", |e| matches!(e, Event::ItemAdded(Item::Image { .. })))
    else {
        unreachable!()
    };
    assert_eq!((source, width, caption.as_deref()), (ImageSource::Screenshot, 8, Some("window")));
    assert!(path.starts_with(h.dir.join("agent").join("screenshots")));
    h.until_status(Status::Done);
    // The model sees the image in the tool result.
    let last = h.requests().pop().unwrap();
    assert!(last.messages.iter().any(|m| matches!(m, Message::ToolResult(_)) && has_image(m)));
}

/// A tool with a card: it streams one while it runs and ends with another.
struct CardedTool;

fn service_card(state: dove_agent_model::ServiceState) -> dove_agent_model::ToolCard {
    dove_agent_model::ToolCard::Service(dove_agent_model::ServiceCard {
        name: "web".into(),
        command: "node server.js".into(),
        cwd: PathBuf::from("project"),
        pid: 42,
        state,
        port: Some(4321),
        ready_in: None,
        log: vec!["listening on 4321".into()],
        started_at: 1_700_000_000_000,
        ran_for: None,
    })
}

impl crate::tools::HostTool for CardedTool {
    fn name(&self) -> &str {
        "carded"
    }

    fn description(&self) -> &str {
        "Starts a service"
    }

    fn parameters(&self) -> Json {
        json!({ "type": "object", "properties": {} })
    }

    fn run(&self, _args: Json, cx: &ToolCx) -> ToolOutput {
        (cx.card)(service_card(dove_agent_model::ServiceState::Starting));
        let mut output = crate::tools::util::ok("Started `web`: ready.");
        output.details.card = Some(service_card(dove_agent_model::ServiceState::Ready));
        output
    }
}

#[test]
fn a_card_streams_ends_and_comes_back_with_the_chat_but_never_reaches_the_model() {
    let respond = |ctx: &Context, _: &StreamOptions, sink: Sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if results(ctx).is_empty() {
            reply(sink, vec![call("c1", "carded", json!({}))], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("It runs.")], StopReason::Stop);
        }
    };
    let card_of = |event: &Event| match event {
        Event::ItemUpdated(Item::Tool(call)) | Event::ItemAdded(Item::Tool(call)) => call.card.clone(),
        _ => None,
    };
    let dir;
    {
        let mut setup = Setup::new(respond);
        setup.overrides = Overrides { host_tools: vec![Arc::new(CardedTool)], ..Overrides::default() };
        let mut h = Harness::start(setup);
        h.until_status(Status::Idle);
        h.send(Command::Prompt { text: "start it".into(), attachments: Vec::new() });
        let streamed = h.until("the streamed card", |event| card_of(event).is_some());
        assert_eq!(card_of(&streamed), Some(service_card(dove_agent_model::ServiceState::Starting)));
        let done = h.until("the final card", |event| {
            matches!(event, Event::ItemUpdated(Item::Tool(call)) if call.status == ToolStatus::Done)
        });
        assert_eq!(card_of(&done), Some(service_card(dove_agent_model::ServiceState::Ready)));
        h.until_status(Status::Done);
        let last = h.requests().pop().unwrap();
        let result = last
            .messages
            .iter()
            .find_map(|message| match message {
                Message::ToolResult(result) => Some(result.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(result.content, vec![Content::Text { text: "Started `web`: ready.".into(), text_signature: None }]);
        dir = h.dir.clone();
        h.dir = std::env::temp_dir().join("dove-agent-loop-nonexistent");
    }
    let _cleanup = Cleanup(dir.clone());
    let store = Arc::new(SessionStore::open(&dir.join("agent")).unwrap());
    let cwd = dir.join("project");
    let id = store.list_recent(&cwd, 1).unwrap()[0].id.clone();
    let entries = store.branch(&id).unwrap();
    let tool = crate::agent_loop::transcript_items(&entries, &cwd)
        .into_iter()
        .find_map(|(item, _)| match item {
            Item::Tool(call) => Some(call),
            _ => None,
        })
        .unwrap();
    assert_eq!(tool.card, Some(service_card(dove_agent_model::ServiceState::Ready)), "a watcher's transcript has it");
    let provider = Arc::new(FakeProvider::new(Box::new(respond)));
    let mut providers = Providers::default();
    providers.register(provider);
    let deps = RuntimeDeps {
        providers: Arc::new(providers),
        catalog: Arc::new(Catalog::from_models(vec![model()])),
        creds: Arc::new(FakeCreds { failures: Mutex::new(Vec::new()) }),
        sessions: store,
        mcp: None,
        agent_dir: dir.join("agent"),
        overrides: Overrides { host_tools: vec![Arc::new(CardedTool)], ..Overrides::default() },
    };
    let session = start_with(deps, StartOptions { cwd, model: None, resume: Some(id), flow: None }, Hooks::default()).unwrap();
    let events = session.events();
    let mut seen = Vec::new();
    while !matches!(seen.last(), Some(Event::Status(Status::Idle))) {
        seen.push(smol::block_on(events.recv()).unwrap());
    }
    let replayed: Vec<_> = seen.iter().filter_map(card_of).collect();
    assert_eq!(replayed, vec![service_card(dove_agent_model::ServiceState::Ready)], "the reopened chat draws the same card");
}

/// A tool that paid for a model request of its own (`web` search).
struct PaidTool;

impl crate::tools::HostTool for PaidTool {
    fn name(&self) -> &str {
        "paid"
    }

    fn description(&self) -> &str {
        "Asks a model"
    }

    fn parameters(&self) -> Json {
        json!({ "type": "object", "properties": {} })
    }

    fn run(&self, _args: Json, _cx: &ToolCx) -> ToolOutput {
        let mut output = crate::tools::util::ok("answered");
        let mut usage = dove_llm::Usage { input: 1000, output: 10, ..dove_llm::Usage::default() };
        usage.cost.total = 0.25;
        output.details.usage = Some(usage);
        output
    }
}

#[test]
fn what_a_tool_paid_for_counts_in_the_session_cost() {
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if results(ctx).is_empty() {
            reply(sink, vec![call("c1", "paid", json!({}))], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("Done.")], StopReason::Stop);
        }
    });
    setup.overrides = Overrides { host_tools: vec![Arc::new(PaidTool)], ..Overrides::default() };
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "ask".into(), attachments: Vec::new() });
    h.until("the tool's cost", |e| matches!(e, Event::Usage(usage) if usage.cost_usd.is_some_and(|cost| cost >= 0.25)));
    h.until_status(Status::Done);
}

/// A lead hands "write notes" to one isolated worker (with `merge`, if
/// given) and the turn runs to its end.
fn isolated_notes(merge: Option<&'static str>) -> Harness {
    let project: Arc<Mutex<Option<PathBuf>>> = Arc::default();
    let target = project.clone();
    let mut setup = Setup::new(move |ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let first = user_texts(ctx).first().cloned().unwrap_or_default();
        if let Some(path) = first.split("write notes at ").nth(1) {
            // The worker: names the file by the lead's absolute path.
            if results(ctx).is_empty() {
                let args = json!({ "path": path.trim(), "content": "isolated notes\n" });
                reply(sink, vec![call("w1", "write", args)], StopReason::ToolUse);
            } else {
                reply(sink, vec![call("y1", "yield", json!({ "result": "wrote the notes" }))], StopReason::ToolUse);
            }
            return;
        }
        if results(ctx).is_empty() {
            let path = target.lock().unwrap().clone().unwrap().join("notes.txt");
            let mut task = json!({ "task": format!("write notes at {}", path.display()), "isolated": true });
            if let Some(merge) = merge {
                task["merge"] = json!(merge);
            }
            let tasks = json!({ "context": "Notes", "blocking": true, "tasks": [task] });
            reply(sink, vec![call("t1", "task", tasks)], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("Merged.")], StopReason::Stop);
        }
    });
    setup.config = Some(json!({ "approvals": { "mode": "yolo" } }));
    setup.tools = Some(Box::new(|| {
        vec![Arc::new(crate::tools::write::WriteTool) as Arc<dyn Tool>, Arc::new(TaskTool::new(&[], false))]
    }));
    let mut h = Harness::start(setup);
    *project.lock().unwrap() = Some(h.cwd.clone());
    std::fs::write(h.cwd.join("existing.txt"), "kept\n").unwrap();
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "write the notes".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    h
}

#[test]
fn an_isolated_worker_edits_its_copy_and_merges_back() {
    let h = isolated_notes(None);

    let main_path = crate::tools::util::canonical_key(&h.cwd.join("notes.txt"));
    assert_eq!(std::fs::read_to_string(&main_path).unwrap(), "isolated notes\n", "merged into the lead's tree");
    // The worker's edits reach the UI with the lead's paths, as edits that
    // merge on their own (not held), and nothing says they stayed out.
    assert!(!h.seen.iter().any(|e| matches!(e, Event::WorkerUnmerged { .. })), "a clean merge is in the tree");
    let edits: Vec<&dove_agent_model::ToolCall> = h
        .seen
        .iter()
        .filter_map(|e| match e {
            Event::WorkerTool { agent, call, held: false } if &**agent == "Worker1" => Some(call),
            _ => None,
        })
        .collect();
    let done = edits.iter().rev().find(|call| call.status == ToolStatus::Done).expect("the write's final update");
    assert_eq!(done.locations, std::slice::from_ref(&main_path));
    assert_eq!(done.diff.as_ref().map(|diff| diff.path.clone()), Some(main_path));
    // The lead reads what merged; the copy is gone.
    let last = h.requests().pop().unwrap();
    let (_, output, _) = &results(&last)[0];
    assert!(output.contains("merged its changes cleanly into notes.txt"), "{output}");
    let worktrees = h.dir.join("agent").join("worktrees");
    let leftovers: Vec<_> = std::fs::read_dir(&worktrees).unwrap().flat_map(|session| std::fs::read_dir(session.unwrap().path()).unwrap()).collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn a_held_workers_edits_say_so_and_stay_out_of_the_tree() {
    let h = isolated_notes(Some("review"));
    assert!(!h.cwd.join("notes.txt").exists(), "nothing merged on its own");
    let held: Vec<bool> = h
        .seen
        .iter()
        .filter_map(|e| match e {
            Event::WorkerTool { agent, held, .. } if &**agent == "Worker1" => Some(*held),
            _ => None,
        })
        .collect();
    assert!(!held.is_empty() && held.iter().all(|held| *held), "{held:?}");
    assert!(
        h.seen.iter().any(|e| matches!(e, Event::WorkerUnmerged { agent } if &**agent == "Worker1")),
        "the UI hears its change is not in the tree"
    );
}

#[test]
fn workers_can_be_watched_live_and_replayed() {
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let first = user_texts(ctx).first().cloned().unwrap_or_default();
        if let Some(task) = ["alpha", "beta"].into_iter().find(|task| first.ends_with(task)) {
            if results(ctx).is_empty() {
                reply(sink, vec![text(&format!("Working on {task}, step by step.")), call("y1", "yield", json!({ "result": format!("{task} done") }))], StopReason::ToolUse);
            }
            return;
        }
        if results(ctx).is_empty() {
            let tasks = json!({ "context": "Two", "blocking": true, "tasks": [{ "task": "alpha" }, { "task": "beta" }] });
            reply(sink, vec![call("t1", "task", tasks)], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("Both done.")], StopReason::Stop);
        }
    });
    setup.tools = Some(Box::new(|| vec![Arc::new(TaskTool::new(&[], false)) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "go".into(), attachments: Vec::new() });
    h.until_status(Status::Done);

    let Some(session) = h.seen.iter().find_map(|e| match e {
        Event::SessionId(id) => Some(id.clone()),
        _ => None,
    }) else {
        panic!("no session id")
    };
    for (agent, task) in [("Worker1", "alpha"), ("Worker2", "beta")] {
        let own: Vec<&Event> = h
            .seen
            .iter()
            .filter_map(|e| match e {
                Event::Worker { agent: from, event } if &**from == agent => Some(&**event),
                _ => None,
            })
            .collect();
        // Its own transcript: the assignment, the streamed text (whole
        // once the coalesced deltas are added up), its tool, its end.
        assert!(own.iter().any(|e| matches!(e, Event::ItemAdded(Item::User { text, .. }) if text.ends_with(task))), "{agent}: {own:#?}");
        let mut streamed = String::new();
        for event in &own {
            match event {
                Event::ItemAdded(Item::Assistant { text, .. }) => streamed.push_str(text),
                Event::TextDelta { delta, .. } => streamed.push_str(delta),
                _ => {},
            }
        }
        assert_eq!(streamed, format!("Working on {task}, step by step."), "{agent}");
        assert!(own.iter().any(|e| matches!(e, Event::ItemUpdated(Item::Tool(call)) if call.status == ToolStatus::Done)));
        assert!(matches!(own.last(), Some(Event::Status(Status::Done))), "{agent}: {:?}", own.last());
        // None of the other worker's text is tagged as this one's.
        let other = if task == "alpha" { "beta" } else { "alpha" };
        assert!(!own.iter().any(|e| matches!(e, Event::ItemAdded(Item::User { text, .. }) if text.ends_with(other))));

        // Replay from dove.db.
        let items: Vec<Item> = crate::worker_transcript(&h.store, &session, agent).unwrap().into_iter().map(|(item, _)| item).collect();
        assert!(matches!(&items[0], Item::User { text, .. } if text.ends_with(task)), "{items:#?}");
        assert!(items.iter().any(|item| matches!(item, Item::Assistant { text, .. } if text == &format!("Working on {task}, step by step."))));
        assert!(items.iter().any(|item| matches!(item, Item::Tool(call) if call.status == ToolStatus::Done && call.title == "yield")));
    }
    // The lead's own items aren't wrapped; unknown agents replay empty.
    assert!(h.seen.iter().any(|e| matches!(e, Event::ItemAdded(Item::Assistant { text, .. }) if "Both done.".starts_with(text.as_str()))));
    assert!(crate::worker_transcript(&h.store, &session, "Nobody").unwrap().is_empty());
}

/// What a test and its scripted provider share: the lead holds its `task`
/// call open mid-arguments until the test lets it go on; child agents are
/// at work until the test lets them finish (or they are stopped).
#[derive(Default)]
struct Script {
    state: Mutex<Scripted>,
    changed: Condvar,
}

#[derive(Clone, Default)]
struct Scripted {
    /// Times the lead held its stream, and how many the test let go.
    held: usize,
    released: usize,
    /// Child requests' tasks, as they came.
    asked: Vec<String>,
    /// Child requests at work now, and the most at once.
    running: usize,
    most: usize,
    /// Children may yield.
    finish: bool,
}

impl Script {
    fn update(&self, change: impl FnOnce(&mut Scripted)) {
        change(&mut self.state.lock().unwrap());
        self.changed.notify_all();
    }

    fn state(&self) -> Scripted {
        self.state.lock().unwrap().clone()
    }

    /// Wait until `done` holds (or `abort` fires), 20 s at most; whether it holds.
    fn wait(&self, abort: Option<&AbortSignal>, done: impl Fn(&Scripted) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut state = self.state.lock().unwrap();
        while !done(&state) && !abort.is_some_and(|abort| abort.is_aborted()) && Instant::now() < deadline {
            state = self.changed.wait_timeout(state, Duration::from_millis(20)).unwrap().0;
        }
        done(&state)
    }

    /// The lead's side: hold until the test lets go; false when the
    /// response was stopped meanwhile.
    fn hold(&self, abort: &AbortSignal) -> bool {
        let mut at = 0;
        self.update(|s| {
            s.held += 1;
            at = s.held;
        });
        self.wait(Some(abort), |s| s.released >= at) && !abort.is_aborted()
    }

    /// The test's side: the lead holds for the `n`th time.
    fn until_held(&self, n: usize) {
        assert!(self.wait(None, |s| s.held >= n), "the lead never held its call open");
    }

    fn release(&self) {
        self.update(|s| s.released += 1);
    }

    fn finish(&self) {
        self.update(|s| s.finish = true);
    }

    /// A child agent's request: its response begins (so its siblings'
    /// requests, which share its prompt, go out too), it works until it may
    /// finish, then it yields; stopped, its response ends aborted.
    fn child(&self, ctx: &Context, opts: &StreamOptions, sink: Sink) {
        let task = assignment(ctx).unwrap_or_default();
        self.update(|s| {
            s.asked.push(task.clone());
            s.running += 1;
            s.most = s.most.max(s.running);
        });
        let _ = sink(StreamEvent::TextDelta { index: 0, delta: "On it.".into() });
        self.wait(Some(&opts.abort), |s| s.finish);
        self.update(|s| s.running -= 1);
        let done = if opts.abort.is_aborted() {
            message(vec![text("On it.")], StopReason::Aborted, Some("Request was aborted"))
        } else {
            let data = json!({ "result": format!("{task} done") });
            message(vec![text("On it."), call(&format!("y{}", ctx.messages.len()), "yield", data)], StopReason::ToolUse, None)
        };
        let _ = sink(StreamEvent::Done(done));
    }
}

/// A child agent's task (its first message); `None` for the lead.
fn assignment(ctx: &Context) -> Option<String> {
    user_texts(ctx).first()?.strip_prefix("Your assignment:\n\n").map(str::to_owned)
}

fn prompt(text: &str) -> Command {
    Command::Prompt { text: text.into(), attachments: Vec::new() }
}

fn parts(chunks: &[&str]) -> Vec<String> {
    chunks.iter().map(|chunk| (*chunk).to_owned()).collect()
}

/// Stream `task` call `id` (block 0) with its arguments in `chunks`,
/// holding after each but the last. Its whole arguments, or `None` when
/// the response was stopped meanwhile (it then ends aborted).
fn stream_task(sink: Sink, opts: &StreamOptions, script: &Script, id: &str, chunks: &[String]) -> Option<Json> {
    let _ = sink(StreamEvent::ToolCallStart { index: 0, id: id.into(), name: "task".into() });
    for (n, chunk) in chunks.iter().enumerate() {
        let _ = sink(StreamEvent::ToolCallDelta { index: 0, partial_json: chunk.clone() });
        if n + 1 < chunks.len() && !script.hold(&opts.abort) {
            let _ = sink(StreamEvent::Done(message(Vec::new(), StopReason::Aborted, Some("Request was aborted"))));
            return None;
        }
    }
    Some(serde_json::from_str(&chunks.concat()).expect("whole arguments"))
}

/// The lead's answer to `who?`: the `agents` roster, then a word.
fn roster_reply(ctx: &Context, sink: Sink) -> bool {
    if user_texts(ctx).last().is_none_or(|text| text != "who?") {
        return false;
    }
    match ctx.messages.last() {
        Some(Message::ToolResult(_)) => reply(sink, vec![text("That's everyone.")], StopReason::Stop),
        _ => reply(sink, vec![call(&format!("a{}", ctx.messages.len()), "agents", json!({}))], StopReason::ToolUse),
    }
    true
}

/// The lead after its `task` call: waits until its background agents have
/// finished, then reports.
fn lead_waits(ctx: &Context, sink: Sink) {
    let waiting = results(ctx).pop().is_some_and(|(tool, text, _)| {
        (tool == "task" && text.starts_with("Started in the background"))
            || (tool == "wait_agents" && !text.starts_with("Every awaited worker"))
    });
    if waiting {
        let wait = call(&format!("w{}", ctx.messages.len()), "wait_agents", json!({ "timeout_seconds": 30 }));
        reply(sink, vec![wait], StopReason::ToolUse);
    } else {
        reply(sink, vec![text("Done.")], StopReason::Stop);
    }
}

/// A lead that answers prompt `n` (its text is the number) with a `task`
/// call streamed as `calls[n]`, held after each chunk but the last, then
/// waits for its agents; `who?` gets the roster. Children run `script`.
fn streaming_lead(script: &Arc<Script>, calls: Vec<Vec<String>>) -> Setup {
    let script = script.clone();
    Setup::new(move |ctx, opts, sink| {
        if title_reply(ctx, sink) || roster_reply(ctx, sink) {
            return;
        }
        if assignment(ctx).is_some() {
            return script.child(ctx, opts, sink);
        }
        let numbered = |m: &Message| matches!(m, Message::User(user) if own_text(&user.content).parse::<usize>().is_ok());
        let asked = ctx.messages.iter().rposition(numbered).filter(|&at| !ctx.messages[at..].iter().any(|m| matches!(m, Message::ToolResult(_))));
        let Some(at) = asked else { return lead_waits(ctx, sink) };
        let Message::User(user) = &ctx.messages[at] else { unreachable!() };
        let n: usize = own_text(&user.content).parse().unwrap();
        let id = format!("t{n}");
        if let Some(args) = stream_task(sink, opts, &script, &id, &calls[n]) {
            let _ = sink(StreamEvent::Done(message(vec![call(&id, "task", args)], StopReason::ToolUse, None)));
        }
    })
}

/// The lead's latest request.
fn lead_request(h: &Harness) -> Context {
    h.requests().into_iter().rev().find(|ctx| assignment(ctx).is_none()).expect("a lead request")
}

/// The subagent list as of the last `Event::Subagents` in `events`.
fn last_list(events: &[Event]) -> Vec<dove_agent_model::Subagent> {
    events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::Subagents(list) => Some(list.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

fn until_call_ran(h: &mut Harness) {
    h.until("the task call's result", |e| matches!(e, Event::ItemUpdated(Item::Tool(call)) if call.status == ToolStatus::Done));
}

/// What the session database keeps of agent `name`: its `flock_agents`
/// and `flock_entries` rows, and the bus messages from or to it.
fn saved_rows(h: &Harness, name: &str) -> (i64, i64, i64) {
    h.store
        .connection()
        .query_row(
            "SELECT (SELECT count(*) FROM flock_agents WHERE name = ?1), (SELECT count(*) FROM flock_entries WHERE agent = ?1), \
             (SELECT count(*) FROM messages m WHERE m.from_agent = ?1 \
              OR EXISTS (SELECT 1 FROM message_recipients r WHERE r.message_id = m.id AND r.agent = ?1))",
            [name],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
}

/// Held mid-call since event `from`: none of the call's agents started (the
/// subagent list didn't change, no child request came after the `asked`
/// ones).
fn assert_none_started(h: &mut Harness, script: &Script, from: usize, asked: usize, case: &str) {
    std::thread::sleep(Duration::from_millis(300));
    h.drain();
    let before = last_list(&h.seen[..from]);
    let changed = h.seen[from..].iter().any(|e| matches!(e, Event::Subagents(list) if *list != before));
    assert!(!changed && script.state().asked.len() == asked, "{case}: an agent started early: {:#?}", &h.seen[from..]);
}

/// `name`, started early for a call that never ran, left nothing behind:
/// its request was stopped, it isn't listed, it woke nobody, the bus
/// doesn't seat it, the session database keeps nothing of it and it said
/// nothing.
fn assert_left_no_trace(h: &mut Harness, script: &Script, name: &str) {
    assert!(script.wait(None, |s| s.running == 0), "{name} still works");
    if last_list(&h.seen).iter().any(|s| s.name == name) {
        h.until(&format!("{name} unlisted"), |e| matches!(e, Event::Subagents(list) if !list.iter().any(|s| s.name == name)));
    }
    let sent = h.requests().len();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(h.requests().len(), sent, "a request after the turn ended");
    h.send(prompt("who?"));
    h.until_status(Status::Done);
    let roster = h.requests().iter().rev().find_map(|ctx| results(ctx).into_iter().rev().find(|(tool, _, _)| tool == "agents"));
    let roster = roster.expect("the roster").1;
    assert!(!roster.contains(&format!("@{name}")), "{roster}");
    let deadline = Instant::now() + Duration::from_secs(10);
    while saved_rows(h, name) != (0, 0, 0) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(saved_rows(h, name), (0, 0, 0), "{name}'s flock_agents, flock_entries and message rows");
    assert!(!h.seen.iter().any(|e| matches!(e, Event::AgentMessage { from, .. } if &**from == name)));
}

#[test]
fn an_agent_starts_while_its_task_call_streams_and_the_call_adopts_it() {
    let script = Arc::new(Script::default());
    let call = parts(&[r#"{"context":"Two","tasks":[{"task":"alpha"},"#, r#"{"task":"beta"}]}"#]);
    let mut h = Harness::start(streaming_lead(&script, vec![call]));
    h.until_status(Status::Idle);
    h.send(prompt("0"));
    // Held after the first item: its agent is at work, the second's isn't.
    script.until_held(1);
    assert!(script.wait(None, |s| s.asked == ["alpha"]), "{:?}", script.state().asked);
    h.until("Worker1 listed", |e| matches!(e, Event::Subagents(list) if list.iter().any(|s| s.name == "Worker1")));
    h.drain();
    assert!(!last_list(&h.seen).iter().any(|s| s.name == "Worker2"));
    script.release();
    until_call_ran(&mut h);
    script.finish();
    h.until_status(Status::Done);

    // The call reports both as it always did.
    let (tool, started, is_error) = results(&lead_request(&h)).into_iter().find(|(tool, _, _)| tool == "task").unwrap();
    assert!(!is_error && tool == "task");
    assert!(started.starts_with("Started in the background: Worker1 (worker, fake/m1), Worker2 (worker, fake/m1)."), "{started}");
    // Each started once: one conversation, one entry, one saved row.
    let mut asked = script.state().asked;
    asked.sort();
    assert_eq!(asked, ["alpha", "beta"]);
    for event in &h.seen {
        if let Event::Subagents(list) = event {
            assert!(list.iter().all(|s| !s.name.contains('-')), "{list:?}");
        }
    }
    let names: Vec<String> = last_list(&h.seen).into_iter().map(|s| s.name).collect();
    assert_eq!(names, ["Worker1", "Worker2"]);
    assert_eq!((saved_rows(&h, "Worker1").0, saved_rows(&h, "Worker2").0), (1, 1));
}

#[test]
fn an_item_that_closes_before_the_context_starts_once_the_context_arrives() {
    let script = Arc::new(Script::default());
    let call = parts(&[r#"{"tasks":[{"task":"alpha"}],"#, r#""context":"Late","#, r#""blocking":false}"#]);
    let mut h = Harness::start(streaming_lead(&script, vec![call]));
    h.until_status(Status::Idle);
    let from = h.seen.len();
    h.send(prompt("0"));
    script.until_held(1);
    assert_none_started(&mut h, &script, from, 0, "before the context");
    script.release();
    // The context is in, the call still streams: now it starts.
    script.until_held(2);
    assert!(script.wait(None, |s| s.asked == ["alpha"]), "{:?}", script.state().asked);
    script.release();
    until_call_ran(&mut h);
    script.finish();
    h.until_status(Status::Done);

    let started = results(&lead_request(&h)).into_iter().find(|(tool, _, _)| tool == "task").unwrap().1;
    assert!(started.starts_with("Started in the background: Worker1 (worker, fake/m1)."), "{started}");
    assert_eq!(script.state().asked, ["alpha"]);
    let child = h.requests().into_iter().find(|ctx| assignment(ctx).is_some()).unwrap();
    assert!(child.system.iter().any(|block| block.contains("# Batch context\n") && block.contains("\n\nLate")));
}

#[test]
fn blocking_resumed_and_approved_calls_start_nothing_while_they_stream() {
    // Each held with its items whole: a blocking item, a call-wide
    // `blocking` before the items, an item that resumes the first agent.
    let calls = [
        [r#"{"context":"c","tasks":[{"task":"alpha","blocking":true}]"#, "}"],
        [r#"{"context":"c","blocking":true,"tasks":[{"task":"beta"}]"#, "}"],
        [r#"{"context":"c","tasks":[{"task":"again","resume":"Worker1"}]"#, "}"],
    ];
    let script = Arc::new(Script::default());
    script.finish();
    let mut h = Harness::start(streaming_lead(&script, calls.iter().map(|chunks| parts(chunks)).collect()));
    h.until_status(Status::Idle);
    for (n, case) in ["a blocking item", "a blocking call", "a resumed agent"].into_iter().enumerate() {
        let (from, asked) = (h.seen.len(), script.state().asked.len());
        h.send(prompt(&n.to_string()));
        script.until_held(n + 1);
        assert_none_started(&mut h, &script, from, asked, case);
        script.release();
        h.until_status(Status::Done);
        assert_eq!(script.state().asked.len(), asked + 1, "{case}: it runs once the call does");
    }

    // A call the approval policy asks for starts nothing before it is approved.
    let script = Arc::new(Script::default());
    script.finish();
    let mut setup = streaming_lead(&script, vec![parts(&[r#"{"context":"c","tasks":[{"task":"alpha"}]"#, "}"])]);
    setup.config = Some(json!({ "approvals": { "tools": { "task": "ask" } } }));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    let from = h.seen.len();
    h.send(prompt("0"));
    script.until_held(1);
    assert_none_started(&mut h, &script, from, 0, "a call that asks first");
    script.release();
    let Event::ApprovalRequested(asked) = h.until("approval", |e| matches!(e, Event::ApprovalRequested(_))) else {
        unreachable!()
    };
    h.until_status(Status::NeedsYou);
    assert!(script.state().asked.is_empty());
    let allow = asked.options.iter().find(|o| o.kind == ApprovalKind::AllowOnce).unwrap().id.clone();
    h.send(Command::Respond { approval: asked.id.clone(), option: allow });
    h.until_status(Status::Done);
    assert_eq!(script.state().asked, ["alpha"]);
}

#[test]
fn an_agent_started_for_a_stopped_response_leaves_no_trace() {
    let script = Arc::new(Script::default());
    let call = parts(&[r#"{"context":"c","tasks":[{"task":"alpha"},"#, r#"{"task":"beta"}]}"#]);
    let mut h = Harness::start(streaming_lead(&script, vec![call]));
    h.until_status(Status::Idle);
    h.send(prompt("0"));
    script.until_held(1);
    assert!(script.wait(None, |s| s.running == 1), "the first item's agent started early");
    h.send(Command::Cancel);
    h.until_status(Status::Idle);
    assert_left_no_trace(&mut h, &script, "Worker1");
    assert_eq!(script.state().asked, ["alpha"]);
}

/// Agent `name` is listed as done.
fn listed_done(event: &Event, name: &str) -> bool {
    matches!(event, Event::Subagents(list) if list.iter().any(|s| s.name == name && s.status == Status::Done))
}

#[test]
fn an_agent_that_finished_for_a_stopped_response_leaves_no_trace() {
    let script = Arc::new(Script::default());
    script.finish();
    let call = parts(&[r#"{"context":"c","tasks":[{"task":"alpha"},"#, r#"{"task":"beta"}]}"#]);
    let mut h = Harness::start(streaming_lead(&script, vec![call]));
    h.until_status(Status::Idle);
    h.send(prompt("0"));
    script.until_held(1);
    // Done before the response is: time enough to report, had it reported.
    h.until("Worker1 done", |e| listed_done(e, "Worker1"));
    std::thread::sleep(Duration::from_millis(300));
    h.send(Command::Cancel);
    h.until_status(Status::Idle);
    assert_left_no_trace(&mut h, &script, "Worker1");
    assert_eq!(script.state().asked, ["alpha"]);
}

#[test]
fn an_agent_that_finishes_while_its_task_call_streams_reports_once_the_call_runs() {
    let script = Arc::new(Script::default());
    script.finish();
    let call = parts(&[r#"{"context":"c","tasks":[{"task":"alpha"},"#, r#"{"task":"beta"}]}"#]);
    let mut h = Harness::start(streaming_lead(&script, vec![call]));
    h.until_status(Status::Idle);
    h.send(prompt("0"));
    script.until_held(1);
    // Its call may still be stopped: nothing of it reaches the lead yet.
    h.until("Worker1 done", |e| listed_done(e, "Worker1"));
    std::thread::sleep(Duration::from_millis(300));
    h.drain();
    assert!(!h.seen.iter().any(|e| matches!(e, Event::AgentMessage { .. })), "{:#?}", h.seen);
    // The call runs: its result goes to the lead first, then its sibling's,
    // and the lead's wait ends with both.
    script.release();
    h.until_status(Status::Done);
    let reports: Vec<(&str, &str)> = h
        .seen
        .iter()
        .filter_map(|e| match e {
            Event::AgentMessage { from, body, kind: dove_agent_model::MessageKind::Result, .. } => Some((&**from, body.as_str())),
            _ => None,
        })
        .collect();
    assert!(
        matches!(reports[..], [("Worker1", alpha), ("Worker2", beta)] if alpha.contains("alpha done") && beta.contains("beta done")),
        "{reports:#?}"
    );
    assert_eq!(script.state().asked, ["alpha", "beta"]);
}

#[test]
fn an_agent_started_by_a_first_look_that_is_dropped_leaves_no_trace() {
    let script = Arc::new(Script::default());
    let lead = script.clone();
    let setup = with_flock_thinking(Setup::new(move |ctx, opts, sink| {
        if title_reply(ctx, sink) || roster_reply(ctx, sink) {
            return;
        }
        if assignment(ctx).is_some() {
            return lead.child(ctx, opts, sink);
        }
        if opts.effort == Some(dove_llm::Effort::Medium) {
            // The look hands work out and changes a file: it doesn't stand.
            // Held after each item, until the test has seen its agent at work.
            let chunks = parts(&[r#"{"context":"c","tasks":[{"task":"alpha"},"#, r#"{"task":"beta"}"#, "]}"]);
            if let Some(args) = stream_task(sink, opts, &lead, "t1", &chunks) {
                let hasty = call("w1", "write", json!({ "path": "hasty.txt", "content": "done\n" }));
                let _ = sink(StreamEvent::Done(message(vec![call("t1", "task", args), hasty], StopReason::ToolUse, None)));
            }
        } else {
            reply(sink, vec![text("A considered answer.")], StopReason::Stop);
        }
    }));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(prompt("go"));
    script.until_held(1);
    assert!(script.wait(None, |s| s.running == 1), "the first item's agent started early");
    script.release();
    // Dropped before its request went out, an agent would ask nothing.
    script.until_held(2);
    assert!(script.wait(None, |s| s.running == 2), "the second item's agent started early");
    script.release();
    h.until_status(Status::Done);
    assert!(!h.seen.iter().any(|e| matches!(e, Event::ItemAdded(Item::Tool(call)) if call.title == "task")));
    // Both items closed before the look ended: both started, both went.
    assert_left_no_trace(&mut h, &script, "Worker1");
    assert_left_no_trace(&mut h, &script, "Worker2");
    assert_eq!(script.state().asked, ["alpha", "beta"]);
}

#[test]
fn an_agent_started_for_a_call_whose_later_item_is_invalid_leaves_no_trace() {
    let script = Arc::new(Script::default());
    let call = parts(&[r#"{"context":"c","tasks":[{"task":"alpha"},"#, r#"{"task":"beta","role":"@smol"}]}"#]);
    let mut h = Harness::start(streaming_lead(&script, vec![call]));
    h.until_status(Status::Idle);
    h.send(prompt("0"));
    script.until_held(1);
    assert!(script.wait(None, |s| s.running == 1), "the first item's agent started early");
    script.release();
    h.until_status(Status::Done);
    let refused = "tasks[1].role `@smol` isn't a role; use one of lead, worker, runner, reviewer";
    assert_eq!(results(&lead_request(&h))[0], ("task".to_owned(), refused.to_owned(), true));
    assert_left_no_trace(&mut h, &script, "Worker1");
    assert_eq!(script.state().asked, ["alpha"]);
}

#[test]
fn a_call_never_runs_more_than_max_concurrency_agents_at_once_early_ones_included() {
    use crate::subagent::registry::MAX_CONCURRENCY;
    let items: Vec<String> = (1..=MAX_CONCURRENCY + 2).map(|n| format!(r#"{{"task":"t{n}"}}"#)).collect();
    let (last, early) = items.split_last().unwrap();
    let call = vec![format!(r#"{{"context":"c","tasks":[{},"#, early.join(",")), format!("{last}]}}")];
    let script = Arc::new(Script::default());
    let mut h = Harness::start(streaming_lead(&script, vec![call]));
    h.until_status(Status::Idle);
    h.send(prompt("0"));
    // Held with all but one item out: as many as may run at once are at work.
    script.until_held(1);
    assert!(script.wait(None, |s| s.running == MAX_CONCURRENCY), "{} at work", script.state().running);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(script.state().most, MAX_CONCURRENCY);
    // The call runs; the rest wait for a seat.
    script.release();
    until_call_ran(&mut h);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(script.state().most, MAX_CONCURRENCY);
    script.finish();
    h.until_status(Status::Done);
    let state = script.state();
    assert_eq!((state.asked.len(), state.most), (MAX_CONCURRENCY + 2, MAX_CONCURRENCY));
}

/// A provider that searches on its own servers.
struct SearchingProvider;

impl Provider for SearchingProvider {
    fn api(&self) -> Api {
        Api::AnthropicMessages
    }

    fn stream(&self, _model: &Model, _ctx: &Context, _opts: &StreamOptions, _auth: &ResolvedAuth, _sink: Sink) {}

    fn supports_web_search(&self, _model: &Model) -> bool {
        true
    }

    fn web_search(&self, _model: &Model, query: &str, _opts: &StreamOptions, _auth: &ResolvedAuth) -> Result<dove_llm::SearchAnswer, String> {
        Ok(dove_llm::SearchAnswer { queries: vec![query.to_owned()], text: "from the model".into(), ..Default::default() })
    }
}

/// A key for `fake`, and for `tavily` (served at its API host) when one is stored.
struct SearchCreds {
    tavily: Option<String>,
}

impl CredentialSource for SearchCreds {
    fn resolve(&self, provider: &str) -> anyhow::Result<Option<ResolvedAuth>> {
        let key = |token: &str, base_url: Option<String>| ResolvedAuth { kind: AuthKind::ApiKey, token: token.into(), base_url, ..Default::default() };
        Ok(match provider {
            "fake" => Some(key("test-key", None)),
            "tavily" => self.tavily.clone().map(|base| key("tvly-key", Some(base))),
            _ => None,
        })
    }

    fn report_failure(&self, _credential_id: i64, _class: ErrorClass) {}
}

/// Answer one request on a loopback port with `body`; the request line and
/// headers come back on the channel.
fn serve_once(body: &'static str) -> (String, std::sync::mpsc::Receiver<Vec<String>>) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else { return };
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let (mut lines, mut length) = (Vec::new(), 0);
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let line = line.trim_end().to_owned();
            if line.is_empty() {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
            lines.push(line);
        }
        reader.read_exact(&mut vec![0; length]).unwrap();
        let _ = tx.send(lines);
        let head = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body.as_bytes());
    });
    (format!("http://{address}"), rx)
}

#[test]
fn a_stored_search_api_key_takes_web_search_over_from_the_models_provider() {
    let n = DIRS.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("dove-agent-search-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (cwd, agent_dir) = (dir.join("project"), dir.join("agent"));
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&agent_dir).unwrap();
    let store = Arc::new(SessionStore::open(&agent_dir).unwrap());
    let shared = |creds: SearchCreds| {
        let mut providers = Providers::default();
        providers.register(Arc::new(SearchingProvider));
        let deps = RuntimeDeps {
            providers: Arc::new(providers),
            catalog: Arc::new(Catalog::from_models(vec![model()])),
            creds: Arc::new(creds),
            sessions: store.clone(),
            mcp: None,
            agent_dir: agent_dir.clone(),
            overrides: Overrides::default(),
        };
        prepare(deps, &StartOptions { cwd: cwd.clone(), model: None, resume: None, flow: None }, Hooks::default()).unwrap().0
    };
    let abort = AbortSignal::default();

    // No search API key: the model's provider searches, as before.
    let search = shared(SearchCreds { tavily: None }).web_searcher(&model()).unwrap();
    assert_eq!(search.model(), "fake/m1");
    assert_eq!(search.search("rust latest", &abort).unwrap().text, "from the model");

    // A stored Tavily key: Tavily searches, with that key.
    let (base, requests) = serve_once(
        r#"{"answer":"Rust 1.99.1.","results":[{"title":"Releases","url":"https://github.com/rust-lang/rust/releases","content":"Version 1.99.1"}]}"#,
    );
    let search = shared(SearchCreds { tavily: Some(base) }).web_searcher(&model()).unwrap();
    assert_eq!(search.model(), "Tavily");
    let answer = search.search("rust latest", &abort).unwrap();
    let request = requests.recv().unwrap();
    assert_eq!(request[0], "POST /search HTTP/1.1");
    assert!(request.iter().any(|line| line.eq_ignore_ascii_case("authorization: Bearer tvly-key")), "{request:?}");
    assert_eq!((answer.text.as_str(), answer.queries.as_slice()), ("Rust 1.99.1.", ["rust latest".to_owned()].as_slice()));
    assert_eq!(answer.sources[0].url, "https://github.com/rust-lang/rust/releases");
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The same range read step after step (the loop DeepSeek falls into; the
/// `builtin/reread` guard): the third read's result carries a nudge, the
/// fourth pauses and asks the user, and Stop ends the turn with nothing
/// more sent.
#[test]
fn the_same_call_again_and_again_is_nudged_then_paused() {
    let steps = Arc::new(AtomicUsize::new(0));
    let counter = steps.clone();
    let mut h = Harness::start(Setup::new(move |ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let n = counter.fetch_add(1, Ordering::SeqCst);
        reply(sink, vec![call(&format!("c{n}"), "read", json!({ "path": "a.txt" }))], StopReason::ToolUse);
    }));
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "read a.txt".into(), attachments: Vec::new() });
    let Event::ApprovalRequested(approval) =
        h.until("a guard's pause", |event| matches!(event, Event::ApprovalRequested(a) if a.id.starts_with("guard-")))
    else {
        unreachable!()
    };
    let options: Vec<&str> = approval.options.iter().map(|option| &*option.id).collect();
    assert_eq!(options, ["guard-continue", "guard-change", "guard-stop"]);
    assert!(approval.title.contains("same range read ×4"), "{}", approval.title);
    h.send(Command::GuardAnswer { approval: approval.id.clone(), answer: dove_agent_model::GuardAnswer::Stop });
    h.until_status(Status::Idle);

    let requests = h.requests();
    assert_eq!(requests.len(), 4, "nothing is sent after the pause is stopped");
    let nudged = |ctx: &Context| results(ctx).iter().any(|(_, text, _)| text.contains("reason=\"guard\""));
    assert!(!nudged(&requests[2]), "two reads are fine");
    let third = results(&requests[3]);
    assert!(third[2].1.starts_with("contents of a.txt") && third[2].1.contains("guard=\"builtin/reread\""), "{third:?}");
    assert!(matches!(requests[3].messages.last(), Some(Message::ToolResult(_))), "the nudge rides on the result: no extra message");
    let firings: Vec<_> = h.seen.iter().filter_map(|event| match event {
        Event::Guard(firing) => Some((firing.guard.to_string(), firing.response, firing.answer.clone())),
        _ => None,
    }).collect();
    use dove_agent_model::{GuardAnswer, GuardResponse};
    assert_eq!(
        firings,
        [
            ("builtin/reread".to_owned(), GuardResponse::Nudge, None),
            ("builtin/reread".to_owned(), GuardResponse::Pause, None),
            ("builtin/reread".to_owned(), GuardResponse::Pause, Some(GuardAnswer::Stop)),
        ]
    );
    // Saved with the conversation, for a resumed chat.
    let saved = h.branch().iter().filter(|body| matches!(body, EntryBody::Custom { custom_type, .. } if custom_type == "dove_guard")).count();
    assert_eq!(saved, 3);
}

/// A tool that fails with the same error whatever it is given.
struct FailingTool;

impl Tool for FailingTool {
    fn spec(&self) -> dove_llm::ToolSpec {
        dove_llm::ToolSpec {
            name: "bash".into(),
            description: "Run a command".into(),
            parameters: json!({ "type": "object", "properties": { "command": { "type": "string" } } }),
            strict: false,
        }
    }

    fn tier(&self, _args: &Json) -> ToolTier {
        ToolTier { tier: Tier::Exec, override_reason: None }
    }

    fn run(&self, _args: Json, _cx: &ToolCx) -> ToolOutput {
        text_output("error[E0425]: cannot find value `x` in this scope\n --> src/lib.rs:3:5\nexit code 101".into(), true)
    }
}

/// The same failure again (`builtin/same-failure`, commands worded
/// differently): the second is nudged, the third pauses and asks; Continue
/// lets the agent go on.
#[test]
fn a_repeated_failing_command_is_nudged_then_escalates_to_a_pause() {
    let steps = Arc::new(AtomicUsize::new(0));
    let counter = steps.clone();
    let mut setup = Setup::new(move |ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let n = counter.fetch_add(1, Ordering::SeqCst);
        let commands = ["cargo test", "cargo test --all", "cargo test -q"];
        match commands.get(n) {
            Some(command) => reply(sink, vec![call(&format!("c{n}"), "bash", json!({ "command": command }))], StopReason::ToolUse),
            None => reply(sink, vec![text("I can't fix it: `x` is undefined.")], StopReason::Stop),
        }
    });
    setup.tools = Some(Box::new(|| vec![Arc::new(FailingTool) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "make the tests pass".into(), attachments: Vec::new() });
    let Event::ApprovalRequested(approval) =
        h.until("a guard's pause", |event| matches!(event, Event::ApprovalRequested(a) if a.id.starts_with("guard-")))
    else {
        unreachable!()
    };
    assert!(approval.title.contains("same failing command ×3"), "{}", approval.title);
    assert_eq!(h.requests().len(), 3, "the pause holds the next request");
    h.send(Command::GuardAnswer { approval: approval.id.clone(), answer: dove_agent_model::GuardAnswer::Continue });
    h.until_status(Status::Done);

    let requests = h.requests();
    assert_eq!(requests.len(), 4);
    let nudges = |ctx: &Context| {
        results(ctx).iter().filter(|(_, text, _)| text.contains("guard=\"builtin/same-failure\"")).count()
    };
    assert_eq!(nudges(&requests[1]), 0, "one failure is fine");
    assert_eq!(nudges(&requests[2]), 1, "the second is nudged, on its result");
    assert!(results(&requests[2])[1].1.contains("has failed 2 times with the same error"));
    assert_eq!(nudges(&requests[3]), 1, "a pause answered Continue adds nothing");
}

/// The task switched from Ask to Always allow while a command waits (the
/// IDE's task box): the switch alone allows that call, and the guard's
/// pause later still reaches the UI. Always allow is about permissions:
/// picked again while the pause shows, it doesn't answer the pause.
#[test]
fn always_allow_mid_turn_allows_the_waiting_call_and_the_guard_still_pauses() {
    let steps = Arc::new(AtomicUsize::new(0));
    let counter = steps.clone();
    let mut setup = Setup::new(move |ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let n = counter.fetch_add(1, Ordering::SeqCst);
        match n {
            0..3 => reply(sink, vec![call(&format!("c{n}"), "bash", json!({ "command": "cargo build" }))], StopReason::ToolUse),
            _ => reply(sink, vec![text("I can't fix it.")], StopReason::Stop),
        }
    });
    setup.config = Some(json!({ "approvals": { "mode": "write" } }));
    setup.tools = Some(Box::new(|| vec![Arc::new(FailingTool) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "build it".into(), attachments: Vec::new() });
    let Event::ApprovalRequested(asked) = h.until("the command's request", |e| matches!(e, Event::ApprovalRequested(_))) else {
        unreachable!()
    };
    assert!(asked.request.is_some(), "a call asking permission");
    h.until_status(Status::NeedsYou);
    h.send(Command::SetApprovalMode { mode: Some("yolo".into()) });
    h.until("the request resolved", |e| matches!(e, Event::ApprovalResolved { id } if *id == asked.id));
    let Event::ApprovalRequested(pause) =
        h.until("a guard's pause", |e| matches!(e, Event::ApprovalRequested(a) if a.id.starts_with("guard-")))
    else {
        unreachable!()
    };
    h.until_status(Status::NeedsYou);
    assert_eq!(h.requests().len(), 3, "the pause holds the next request");
    let asked_again = h.seen.iter().filter(|e| matches!(e, Event::ApprovalRequested(a) if a.request.is_some())).count();
    assert_eq!(asked_again, 1, "the later commands ran unasked");

    h.send(Command::SetApprovalMode { mode: Some("yolo".into()) });
    std::thread::sleep(Duration::from_millis(300));
    h.drain();
    assert!(!h.seen.iter().any(|e| matches!(e, Event::ApprovalResolved { id } if *id == pause.id)), "the pause still waits");
    assert_eq!(h.requests().len(), 3);
    // The chat's card answers it with the pause's own option.
    let go_on = pause.options.iter().find(|option| option.label == "Continue").unwrap().id.clone();
    h.send(Command::Respond { approval: pause.id.clone(), option: go_on });
    h.until_status(Status::Done);
    assert_eq!(h.requests().len(), 4);
}

/// Back from Always allow to Ask mid-turn: the calls after the switch ask.
#[test]
fn ask_mid_turn_asks_for_the_next_call() {
    let (reached, switched) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let (at_second, go) = (reached.clone(), switched.clone());
    let runs = Arc::new(AtomicUsize::new(0));
    let tool_runs = runs.clone();
    let mut setup = Setup::new(move |ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        match results(ctx).len() {
            0 => reply(sink, vec![call("b0", "bash", json!({ "command": "ls" }))], StopReason::ToolUse),
            1 => {
                // The user switches to Ask while the model answers.
                at_second.store(true, Ordering::SeqCst);
                let deadline = Instant::now() + Duration::from_secs(60);
                while !go.load(Ordering::SeqCst) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                reply(sink, vec![call("b1", "bash", json!({ "command": "pwd" }))], StopReason::ToolUse)
            },
            _ => reply(sink, vec![text("done")], StopReason::Stop),
        }
    });
    setup.config = Some(json!({ "approvals": { "mode": "yolo" } }));
    setup.tools = Some(Box::new(move || vec![Arc::new(RunTool { runs: tool_runs.clone() }) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "run things".into(), attachments: Vec::new() });
    let deadline = Instant::now() + Duration::from_secs(60);
    while !reached.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "the second request never came");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(runs.load(Ordering::SeqCst), 1, "the first call ran unasked");
    h.send(Command::SetApprovalMode { mode: Some("write".into()) });
    // Commands reach the turn through a thread of their own: the model
    // answers only once the switch is taken in. A command after it that the
    // turn answers at once (a rewind is refused while it works) says so.
    h.send(Command::Rewind { user_index: 0, files_undone: false });
    h.until("the switch taken in", |e| matches!(e, Event::ItemAdded(Item::Notice { text, .. }) if text.starts_with("Can't rewind")));
    switched.store(true, Ordering::SeqCst);
    let Event::ApprovalRequested(asked) = h.until("the second call's request", |e| matches!(e, Event::ApprovalRequested(_))) else {
        unreachable!()
    };
    assert_eq!(asked.detail.as_deref(), Some("pwd"));
    assert_eq!(runs.load(Ordering::SeqCst), 1, "it waits for the answer");
    h.send(Command::Respond { approval: asked.id.clone(), option: crate::approval::ALLOW_ONCE.into() });
    h.until_status(Status::Done);
    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

/// The same failing `cargo test` three times: on the third step both
/// `builtin/same-call` (a nudge) and `builtin/same-failure` (a pause) fire.
/// Only the pause acts; the same-call firing is noted on it and its nudge
/// is never sent.
#[test]
fn guards_firing_on_one_step_act_once_at_the_highest_rung() {
    let mut setup = Setup::new(move |ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let n = results(ctx).len();
        reply(sink, vec![call(&format!("c{n}"), "bash", json!({ "command": "cargo test" }))], StopReason::ToolUse);
    });
    setup.tools = Some(Box::new(|| vec![Arc::new(FailingTool) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "make the tests pass".into(), attachments: Vec::new() });
    let Event::ApprovalRequested(approval) =
        h.until("a guard's pause", |event| matches!(event, Event::ApprovalRequested(a) if a.id.starts_with("guard-")))
    else {
        unreachable!()
    };
    h.send(Command::GuardAnswer { approval: approval.id.clone(), answer: dove_agent_model::GuardAnswer::Stop });
    h.until_status(Status::Idle);

    let firings: Vec<dove_agent_model::GuardFiring> = h
        .seen
        .iter()
        .filter_map(|event| match event {
            Event::Guard(firing) if firing.answer.is_none() => Some(firing.clone()),
            _ => None,
        })
        .collect();
    let summary: Vec<(String, dove_agent_model::GuardResponse, Vec<String>)> = firings
        .iter()
        .map(|firing| (firing.summary.clone(), firing.response, firing.also.iter().map(|also| also.summary.clone()).collect()))
        .collect();
    use dove_agent_model::GuardResponse::{Nudge, Pause};
    assert_eq!(
        summary,
        [
            ("same failing command ×2".to_owned(), Nudge, vec![]),
            ("same failing command ×3".to_owned(), Pause, vec!["same call ×3".to_owned()]),
        ]
    );
    assert_eq!(&*firings[1].also[0].guard, "builtin/same-call");
    // Nothing of the same-call guard reached the model.
    let requests = h.requests();
    assert_eq!(requests.len(), 3, "the pause holds the fourth request; Stop sends nothing");
    let sent: String = requests.iter().flat_map(|ctx| results(ctx).into_iter().map(|result| result.1)).collect();
    assert!(!sent.contains("exact tool call"), "{sent}");
}

/// An edit tool that records what it ran.
struct EditTool {
    runs: Arc<Mutex<Vec<Json>>>,
}

impl Tool for EditTool {
    fn spec(&self) -> dove_llm::ToolSpec {
        dove_llm::ToolSpec {
            name: "edit".into(),
            description: "Edit a file".into(),
            parameters: json!({ "type": "object", "properties": { "path": { "type": "string" }, "new_string": { "type": "string" } } }),
            strict: false,
        }
    }

    fn tier(&self, _args: &Json) -> ToolTier {
        ToolTier { tier: Tier::Write, override_reason: None }
    }

    fn concurrency(&self, _args: &Json) -> Concurrency {
        Concurrency::Exclusive
    }

    fn run(&self, args: Json, _cx: &ToolCx) -> ToolOutput {
        self.runs.lock().unwrap().push(args);
        text_output("edited".into(), false)
    }
}

/// A project guard (`.dove/guards`) whose pattern an edit's new text
/// matches while it streams: the stream is cut before the edit runs, the
/// partial is dropped, and the step is asked again with the correction at
/// the end; the edit that follows the rule runs.
#[test]
fn a_pattern_guard_rewinds_an_edit_before_it_runs() {
    let edits = Arc::new(Mutex::new(Vec::new()));
    let ran = edits.clone();
    let sent_after_cut = Arc::new(AtomicUsize::new(0));
    let after_cut = sent_after_cut.clone();
    let mut setup = Setup::new(move |ctx, opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let corrected = user_texts(ctx).iter().any(|text| text.starts_with("<dove-guard guard="));
        if !results(ctx).is_empty() {
            reply(sink, vec![text("Done.")], StopReason::Stop);
        } else if corrected {
            let args = json!({ "path": "src/lib.rs", "new_string": "let n = parse(s)?;" });
            reply(sink, vec![call("e2", "edit", args)], StopReason::ToolUse);
        } else {
            // The bad edit, streamed in pieces; the guard cuts it mid-way.
            let _ = sink(StreamEvent::ToolCallStart { index: 0, id: "e1".into(), name: "edit".into() });
            // The path first (as models write it), then a long new text.
            let body = format!("let n = parse(s).unwrap();\n{}", "let m = n + 1;\n".repeat(40));
            let json = format!("{{\"path\":\"src/lib.rs\",\"new_string\":{}}}", serde_json::to_string(&body).unwrap());
            let mut pieces = json.as_bytes().chunks(8).map(|chunk| String::from_utf8_lossy(chunk).into_owned());
            // Once every piece is out, the response stays open (as a real
            // one streams on) until the guard, which reads the pieces on
            // another thread, cuts it, or 10 s pass.
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if opts.abort.is_aborted() {
                    after_cut.fetch_add(1, Ordering::SeqCst);
                    return;
                }
                match pieces.next() {
                    Some(piece) => {
                        let _ = sink(StreamEvent::ToolCallDelta { index: 0, partial_json: piece });
                    },
                    None if Instant::now() >= deadline => break,
                    None => {},
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let args: Json = serde_json::from_str(&json).unwrap();
            let _ = sink(StreamEvent::Done(message(vec![call("e1", "edit", args)], StopReason::ToolUse, None)));
        }
    });
    setup.tools = Some(Box::new(move || vec![Arc::new(EditTool { runs: ran.clone() }) as Arc<dyn Tool>]));
    let mut h = Harness::start_with_files(setup, &[(
        ".dove/guards/no-unwrap.md",
        "---\ndescription: Library code returns errors\ncondition: '\\.unwrap\\(\\)'\nscope: tool:edit(*.rs)\n---\nDon't `unwrap()` in library code: return the error with `?`.\n",
    )]);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "parse it".into(), attachments: Vec::new() });
    h.until_status(Status::Done);

    let edits = edits.lock().unwrap().clone();
    assert_eq!(edits, [json!({ "path": "src/lib.rs", "new_string": "let n = parse(s)?;" })], "only the corrected edit ran");
    // The cut request's thread notices the abort on its own time, which on a
    // loaded machine can be after the turn is done.
    let deadline = Instant::now() + Duration::from_secs(10);
    while sent_after_cut.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(sent_after_cut.load(Ordering::SeqCst), 1, "the request was cut while it streamed");
    let requests = h.requests();
    assert_eq!(requests.len(), 3);
    // The retry is the first request plus the correction: the prefix holds.
    assert_eq!(requests[1].messages[..requests[0].messages.len()], requests[0].messages[..]);
    assert_eq!(requests[1].messages.len(), requests[0].messages.len() + 1);
    let correction = user_texts(&requests[1]).pop().unwrap();
    assert!(correction.contains("guard=\"no-unwrap\"") && correction.contains("<matched>") && correction.contains(".unwrap()"), "{correction}");
    let firing = h.seen.iter().find_map(|event| match event {
        Event::Guard(firing) => Some(firing.clone()),
        _ => None,
    });
    let firing = firing.expect("a firing");
    assert_eq!(firing.response, dove_agent_model::GuardResponse::Rewind);
    assert_eq!(firing.source.origin, dove_agent_model::GuardOrigin::Project);
    assert!(firing.dropped.as_ref().is_some_and(|dropped| !dropped.items.is_empty()));
    // The dropped call never shows as run; no user message was added.
    assert_eq!(h.branch().iter().filter(|body| matches!(body, EntryBody::Message { message: Message::User(_) })).count(), 1);
}

/// The light model's draft of a guard from the user's correction.
const DRAFT: &str = r#"{"id": "no-rm-build", "name": "Keep the build folder", "description": "The user cleans with cargo clean",
 "kind": "pattern", "condition": ["rm\\s+-rf\\s+build"], "scope": ["tool:bash"], "ladder": ["rewind", "pause"],
 "message": "Don't delete the build folder; run `cargo clean` instead."}"#;

/// A denial with a reason (a steer while the call waits for approval)
/// becomes a suggested guard: drafted by the light model, validated, shown,
/// its cost counted. Nothing is saved until the user saves it; saved, it is
/// a project guard file, and the next time the agent tries the same thing
/// it fires (the session reads guards saved since its last prompt).
#[test]
fn a_denial_with_a_reason_becomes_a_guard_the_user_saves_and_it_fires_next_time() {
    let runs = Arc::new(AtomicUsize::new(0));
    let tool_runs = runs.clone();
    let drafts = Arc::new(AtomicUsize::new(0));
    let drafted = drafts.clone();
    let mut setup = Setup::new(move |ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if ctx.system.iter().any(|system| system.contains("into a guard")) {
            drafted.fetch_add(1, Ordering::SeqCst);
            reply(sink, vec![text(DRAFT)], StopReason::Stop);
            return;
        }
        let last = user_texts(ctx).pop().unwrap_or_default();
        if last.starts_with("<dove-guard guard=") {
            reply(sink, vec![text("Cleaning with `cargo clean` instead.")], StopReason::Stop);
        } else if last.contains("Don't delete") {
            reply(sink, vec![text("Understood: I'll use cargo clean.")], StopReason::Stop);
        } else {
            reply(sink, vec![call("rm", "bash", json!({ "command": "rm -rf build" }))], StopReason::ToolUse);
        }
    });
    setup.config = Some(json!({ "approvals": { "mode": "write" } }));
    setup.tools = Some(Box::new(move || vec![Arc::new(RunTool { runs: tool_runs.clone() }) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "clean the build".into(), attachments: Vec::new() });
    h.until("the approval", |event| matches!(event, Event::ApprovalRequested(_)));
    h.send(Command::Steer { text: "Don't delete the build folder, run cargo clean instead".into(), attachments: Vec::new() });
    let Event::GuardSuggestion(suggestion) = h.until("a suggestion", |event| matches!(event, Event::GuardSuggestion(_))) else {
        unreachable!()
    };
    assert_eq!(&*suggestion.guard, "no-rm-build");
    assert_eq!(suggestion.correction, dove_agent_model::CorrectionKind::Denied);
    assert_eq!(suggestion.because, "Don't delete the build folder, run cargo clean instead");
    assert_eq!(suggestion.summary, "rewind `rm -rf build` in bash");
    assert_eq!(suggestion.status, dove_agent_model::SuggestionStatus::Open);
    assert!(suggestion.cost_usd > 0.0, "the draft is priced");
    let steer = h.seen.iter().find_map(|event| match event {
        Event::ItemAdded(Item::User { id, text, .. }) if text.starts_with("Don't delete") => Some(id.clone()),
        _ => None,
    });
    assert_eq!(suggestion.anchor, steer, "it shows where the user corrected the agent");
    // The draft comes from a thread of its own: before or after the turn ends.
    if !h.seen.iter().any(|event| matches!(event, Event::Status(Status::Done))) {
        h.until_status(Status::Done);
    }
    h.drain();
    // Not saved on its own; kept with the chat.
    let file = h.cwd.join(".dove").join("guards").join("no-rm-build.md");
    assert!(!file.exists());
    assert!(h.branch().iter().any(|body| matches!(body, EntryBody::Custom { custom_type, .. } if custom_type == "dove_guard_suggestion")));
    // Its cost is the session's.
    let spent = h.seen.iter().rev().find_map(|event| match event {
        Event::Usage(usage) => usage.cost_usd,
        _ => None,
    });
    assert!(spent.is_some_and(|spent| spent >= suggestion.cost_usd), "{spent:?}");

    // The user saves it to the project.
    let agent_dir = h.dir.join("agent");
    let saved = crate::guards::learn::save_suggestion(&agent_dir, &suggestion.id, &h.cwd.join(".dove").join("guards"), None).unwrap();
    assert_eq!(saved, file);

    // Next time: the guard rewinds the call before it runs.
    h.send(Command::Prompt { text: "clean the build again".into(), attachments: Vec::new() });
    let Event::Guard(firing) = h.until("the learned guard", |event| matches!(event, Event::Guard(_))) else { unreachable!() };
    assert_eq!(&*firing.guard, "no-rm-build");
    assert_eq!(firing.response, dove_agent_model::GuardResponse::Rewind);
    assert_eq!(firing.source.origin, dove_agent_model::GuardOrigin::Project);
    h.until_status(Status::Done);
    assert_eq!(runs.load(Ordering::SeqCst), 0, "rm -rf build never ran");
    assert_eq!(drafts.load(Ordering::SeqCst), 1, "one draft, for one correction");
}

/// A session where no guard fires sends what it would without guards: the
/// requests carry nothing of them, and nothing is saved.
#[test]
fn guards_that_dont_fire_cost_nothing() {
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if results(ctx).is_empty() {
            reply(sink, vec![call("c1", "read", json!({ "path": "a.txt" }))], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("It says hello.")], StopReason::Stop);
        }
    });
    setup.config = Some(json!({}));
    let mut h = Harness::start_with_files(setup, &[
        (".dove/guards/no-unwrap.md", "---\ncondition: 'unwrap\\(\\)'\n---\nNo unwrap.\n"),
        (".dove/guards/no-todo.md", "---\ndescription: No TODOs\ncondition: TODO\nscope: text\n---\nFinish the work.\n"),
    ]);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "what does a.txt say?".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    let requests = h.requests();
    assert_eq!(requests.len(), 2);
    let all: String = requests.iter().flat_map(|ctx| user_texts(ctx).into_iter().chain(results(ctx).into_iter().map(|r| r.1))).collect();
    assert!(!all.contains("guard"), "{all}");
    assert!(!h.seen.iter().any(|event| matches!(event, Event::Guard(_) | Event::GuardProblems(_))));
    assert!(!h.branch().iter().any(|body| matches!(body, EntryBody::Custom { custom_type, .. } | EntryBody::CustomMessage { custom_type, .. } if custom_type.starts_with("dove_guard"))));
}

/// A guard file that can't be used is reported at start; the session runs.
#[test]
fn a_bad_guard_file_is_reported_and_the_session_runs() {
    let setup = Setup::new(|ctx, _opts, sink| {
        if !title_reply(ctx, sink) {
            reply(sink, vec![text("Hi.")], StopReason::Stop);
        }
    });
    let mut h = Harness::start_with_files(setup, &[(".dove/guards/broken.md", "---\ncondition: '(?<=look)behind'\n---\nNo.\n")]);
    let Event::GuardProblems(problems) = h.until("the problems", |event| matches!(event, Event::GuardProblems(_))) else {
        unreachable!()
    };
    assert_eq!(problems.len(), 1);
    assert!(problems[0].error.contains("look-around"), "{problems:?}");
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "hello".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
}

/// DeepSeek keeps every prefix in its disk cache for hours: a wait sends
/// nothing to keep it warm (each refresh would be a paid request).
#[test]
fn a_deepseek_conversation_is_not_kept_warm() {
    let gate = Arc::new(Gate::default());
    let tool_gate = gate.clone();
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if results(ctx).is_empty() {
            reply(sink, vec![call("c1", "read", json!({ "path": "slow.txt" }))], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("Built.")], StopReason::Stop);
        }
    });
    setup.tools = Some(Box::new(move || vec![Arc::new(ReadTool { gate: Some(tool_gate.clone()) }) as Arc<dyn Tool>]));
    setup.keep_warm_after = Some(Duration::from_millis(20));
    setup.models = vec![Model {
        id: "deepseek-v4-pro".into(),
        pricing: Pricing { input: 1.32, output: 3.96, cache_read: 0.044, cache_write: 0.0 },
        ..model()
    }];
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "build it".into(), attachments: Vec::new() });
    h.until("the tool to start", |e| matches!(e, Event::ItemUpdated(Item::Tool(call)) if call.status == ToolStatus::Running));
    std::thread::sleep(Duration::from_millis(200));
    gate.open();
    h.until_status(Status::Done);
    std::thread::sleep(Duration::from_millis(200));
    assert!(h.refreshes.lock().unwrap().is_empty(), "no refresh during the wait nor after the turn");
    assert_eq!(h.requests().len(), 2);
}

/// A reply the thinking-loop guard cut short is sampled again twice, then
/// the turn ends instead of paying for more loops.
#[test]
fn a_model_that_keeps_looping_is_resampled_twice_then_stopped() {
    let loop_error = "Thinking loop detected: the model repeated near-identical content (repeated an exact 70-character \
                      cycle 15× back-to-back). Treating as a stream stall and retrying.";
    let mut setup = Setup::new(move |ctx, _opts, sink| {
        if !title_reply(ctx, sink) {
            let _ = sink(StreamEvent::Done(message(Vec::new(), StopReason::Error, Some(loop_error))));
        }
    });
    setup.retry_delay = Some(Arc::new(|_| Duration::from_millis(5)));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "fix it".into(), attachments: Vec::new() });
    h.until("failed", |event| matches!(event, Event::Status(Status::Failed(error)) if error.starts_with("Thinking loop detected")));
    assert_eq!(h.requests().len(), 3, "the first try and two resamples");
}

/// DeepSeek writes the reasoning effort's instruction before the first
/// message, so a request at another effort reads nothing from its cache: a
/// DeepSeek lead takes no first look and leads its flock at the session's
/// effort, every request at one effort.
#[test]
fn a_deepseek_lead_keeps_one_effort_through_looks_and_flocks() {
    use dove_llm::Effort::Max;
    let efforts = Arc::new(Mutex::new(Vec::new()));
    let seen = efforts.clone();
    let mut setup = with_flock_thinking(Setup::new(move |ctx, opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let first = user_texts(ctx).first().cloned().unwrap_or_default();
        if first.starts_with("Your assignment:") {
            seen.lock().unwrap().push(("agent", opts.effort));
            reply(sink, vec![call("y1", "yield", json!({ "result": "done" }))], StopReason::ToolUse);
            return;
        }
        let mut seen = seen.lock().unwrap();
        let step = seen.iter().filter(|(who, _)| *who == "lead").count();
        seen.push(("lead", opts.effort));
        drop(seen);
        match step {
            0 => reply(sink, vec![text("Looking."), call("r1", "read", json!({ "path": "notes.txt" }))], StopReason::ToolUse),
            1 => {
                let tasks = json!({ "context": "", "blocking": true, "tasks": [{ "task": "rename" }] });
                reply(sink, vec![call("t1", "task", tasks)], StopReason::ToolUse);
            },
            _ => reply(sink, vec![text("Renamed.")], StopReason::Stop),
        }
    }));
    setup.models[0].id = "deepseek-v4-pro".into();
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "go".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    assert_eq!(*efforts.lock().unwrap(), [("lead", Some(Max)), ("lead", Some(Max)), ("agent", Some(Max)), ("lead", Some(Max))]);
}

/// A reply the loop guard cut short is sampled again, and still paid for:
/// its output as the provider estimated it, its prompt from the request.
#[test]
fn a_reply_cut_short_as_a_loop_is_charged_before_it_is_sampled_again() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    let mut setup = Setup::new(move |ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if counter.fetch_add(1, Ordering::SeqCst) == 0 {
            let mut looped = message(Vec::new(), StopReason::Error, Some("Thinking loop detected: the model repeated near-identical content (x). Treating as a stream stall and retrying."));
            looped.usage = Usage { output: 500, estimated: true, ..Usage::default() };
            let _ = sink(StreamEvent::Done(looped));
        } else {
            reply(sink, vec![text("Fixed.")], StopReason::Stop);
        }
    });
    setup.retry_delay = Some(Arc::new(|_| Duration::from_millis(5)));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "fix it".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    let usage = h.seen.iter().rev().find_map(|e| match e {
        Event::Usage(usage) => Some(usage.clone()),
        _ => None,
    });
    let usage = usage.unwrap();
    assert_eq!(usage.output_tokens, 700, "the cut-off attempt's 500 and the answer's 200");
    assert!(usage.input_tokens > 1000, "the cut-off attempt's prompt is counted too: {}", usage.input_tokens);
}

/// DeepSeek wrote a tool call as text that couldn't be healed: the markup is
/// removed from the kept reply and the `tool-text/tool-call-as-text` guard
/// tells the model its call failed, twice in a row; a reply with a real
/// call (what healing gives) fires nothing and starts the count over; the
/// third in a row pauses and asks.
#[test]
fn a_deepseek_call_written_as_text_is_removed_and_reported_failed() {
    let steps = Arc::new(AtomicUsize::new(0));
    let counter = steps.clone();
    let mut setup = Setup::new(move |ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let n = counter.fetch_add(1, Ordering::SeqCst);
        if n == 2 {
            reply(sink, vec![text("Reading."), call("r1", "read", json!({ "path": "a.txt" }))], StopReason::ToolUse);
            return;
        }
        let leak = "I'll check.\n\n<｜DSML｜parameter name=\"path\" string=\"true\">a.txt</｜DSML｜parameter>\n</｜DSML｜invoke>\n</｜DSML｜tool_calls>";
        reply(sink, vec![text(leak)], StopReason::Stop);
    });
    setup.models = vec![Model { id: "deepseek-v4-flash".into(), ..model() }];
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "check a.txt".into(), attachments: Vec::new() });
    let Event::ApprovalRequested(approval) =
        h.until("the pause", |event| matches!(event, Event::ApprovalRequested(a) if a.id.starts_with("guard-")))
    else {
        unreachable!()
    };
    h.send(Command::GuardAnswer { approval: approval.id.clone(), answer: dove_agent_model::GuardAnswer::Stop });
    h.until_status(Status::Idle);

    let requests = h.requests();
    assert_eq!(requests.len(), 6, "two leaks, a call, two leaks, and the third leak in a row pauses");
    let last = &requests[5];
    let replies: Vec<String> = last
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::Assistant(reply) => Some(crate::agent_loop::text_of(&reply.content)),
            _ => None,
        })
        .collect();
    assert!(replies.iter().all(|reply| !reply.contains("DSML")), "the markup is not kept: {replies:?}");
    let opening = crate::guards::behaviour::DSML_OPENING;
    let reminders = user_texts(last).into_iter().filter(|t| t.contains(opening)).count();
    assert_eq!(reminders, 4, "one mechanism: one reminder per leak, none doubled");
    let fired: Vec<_> = h.seen.iter().filter_map(|event| match event {
        Event::Guard(firing) if firing.answer.is_none() => Some((firing.guard.to_string(), firing.response)),
        _ => None,
    }).collect();
    use dove_agent_model::GuardResponse::{Nudge, Pause};
    let id = "tool-text/tool-call-as-text".to_owned();
    assert_eq!(fired, [(id.clone(), Nudge), (id.clone(), Nudge), (id.clone(), Nudge), (id.clone(), Nudge), (id, Pause)]);
}

/// A service the agent started (a dev server) ends with its session:
/// closing the session stops it, though nothing else told it to.
#[test]
fn a_sessions_services_stop_when_it_closes() {
    use crate::tools::{
        bash::{ShellKind, shell},
        service::{ServiceTool, Services},
    };
    if shell().kind != ShellKind::Bash {
        return;
    }
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if results(ctx).is_empty() {
            let start = json!({ "op": "start", "name": "beat", "command": "while :; do echo x >> beat.txt; sleep 0.1; done" });
            reply(sink, vec![call("s1", "service", start)], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("It runs.")], StopReason::Stop);
        }
    });
    setup.tools = Some(Box::new(|| vec![Arc::new(ServiceTool::new(Services::new(None))) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(prompt("start the server"));
    h.until_status(Status::Done);
    let beat = h.cwd.join("beat.txt");
    let size = || std::fs::metadata(&beat).map_or(0, |meta| meta.len());
    let beating = || {
        let before = size();
        std::thread::sleep(Duration::from_millis(800));
        size() != before
    };
    assert!(beating(), "the service runs: {:?}", results(h.requests().last().unwrap()));
    h.send(Command::Close);
    h.until("the session's end", |event| matches!(event, Event::Exited { .. }));
    std::thread::sleep(Duration::from_millis(300));
    assert!(!beating(), "the service outlived its session");
}

/// Work that looks done (a passed check run again with nothing changed, or
/// polling a service after it) names the services still running beside the
/// checks-passed reminder.
#[test]
fn settled_work_names_the_services_left_running() {
    use crate::tools::{
        bash::{ShellKind, shell},
        service::{ServiceTool, Services},
    };
    if shell().kind != ShellKind::Bash {
        return;
    }
    let check = || json!({ "command": "python -m pytest -q" });
    for (tool, args) in [("bash", check()), ("service", json!({ "op": "logs", "name": "web" }))] {
        let mut setup = Setup::new(move |ctx, _opts, sink| {
            if title_reply(ctx, sink) {
                return;
            }
            match results(ctx).len() {
                0 => {
                    let start = json!({ "op": "start", "name": "web", "command": "echo up; sleep 30", "ready_log": "up" });
                    reply(sink, vec![call("s1", "service", start), call("b1", "bash", check())], StopReason::ToolUse);
                }
                2 => reply(sink, vec![call("again", tool, args.clone())], StopReason::ToolUse),
                _ => reply(sink, vec![text("Done.")], StopReason::Stop),
            }
        });
        setup.tools = Some(Box::new(|| {
            vec![Arc::new(ServiceTool::new(Services::new(None))) as Arc<dyn Tool>, Canned::tool("bash", &["3 passed in 0.1s"], false)]
        }));
        let mut h = Harness::start(setup);
        h.until_status(Status::Idle);
        h.send(prompt("serve it and test it"));
        h.until_status(Status::Done);
        let last = results(h.requests().last().unwrap());
        let (_, again, _) = last.last().unwrap();
        assert!(again.contains("reason=\"checks-passed\""), "{tool}: {last:?}");
        assert!(
            again.ends_with(
                "<system-reminder reason=\"services\">Services still running: web. Stop each one you no longer need with `service stop`.</system-reminder>"
            ),
            "{tool}: {again}"
        );
        h.send(Command::Close);
        h.until("the session's end", |event| matches!(event, Event::Exited { .. }));
    }
}

/// The session's commands keep scratch files in a folder of its own under
/// the system's temp folder, which goes when the session closes.
#[test]
fn a_sessions_scratch_folder_goes_when_it_closes() {
    use crate::tools::bash::{BashTool, ShellKind, shell};
    if shell().kind != ShellKind::Bash {
        return;
    }
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if results(ctx).is_empty() {
            let command = json!({ "command": "echo note > \"$TMPDIR/note.txt\" && echo \"$TMPDIR\"" });
            reply(sink, vec![call("b1", "bash", command)], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("Noted.")], StopReason::Stop);
        }
    });
    setup.tools = Some(Box::new(|| vec![Arc::new(BashTool) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(prompt("take a note"));
    h.until_status(Status::Done);
    let (_, shown, failed) = results(h.requests().last().unwrap()).remove(0);
    assert!(!failed, "{shown}");
    // The folder the command printed; a notice (`Ran for 1.8 s.`) may follow.
    let dir = PathBuf::from(shown.lines().next().unwrap_or_default().trim());
    assert!(dir.join("note.txt").is_file(), "{shown}");
    let temp = crate::tools::util::canonical_key(&std::env::temp_dir().join("dove"));
    assert!(crate::tools::util::canonical_key(&dir).starts_with(&temp), "{shown} is under {}", temp.display());
    h.send(Command::Close);
    h.until("the session's end", |event| matches!(event, Event::Exited { .. }));
    assert!(!dir.exists(), "the scratch folder outlived its session");
}

/// A server the lead ran in the foreground (`npx vite preview`) doesn't
/// hold the turn: once it is up and quiet, `bash` hands it over as a
/// service and the turn goes on. When the task's turn ends, so does the
/// server, though the session stays open.
#[cfg(unix)]
#[test]
fn a_server_bash_kept_running_ends_with_the_tasks_turn() {
    use crate::tools::waiting::testing::FAST;
    let pid_file = std::env::temp_dir().join(format!("dove-served-{}-{}.pid", std::process::id(), DIRS.load(Ordering::SeqCst)));
    let command = format!("echo \"$$\" > '{}'; echo '  Local:   http://localhost:4173/'; exec sleep 120", pid_file.display());
    let mut setup = Setup::new(move |ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if results(ctx).is_empty() {
            reply(sink, vec![call("b1", "bash", json!({ "command": command, "timeout": 900 }))], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("It serves on 4173.")], StopReason::Stop);
        }
    });
    setup.dove_tools = true;
    setup.wait_limits = Some(FAST);
    setup.config = Some(json!({ "approvals": { "mode": "yolo" } }));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(prompt("preview the build"));
    h.until_status(Status::Done);
    let (_, shown, failed) = results(h.requests().last().unwrap()).remove(0);
    assert!(!failed && shown.contains(": it is a server, up]") && shown.contains("Local:   http://localhost:4173/"), "{shown}");
    let pid: u32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
    let _ = std::fs::remove_file(&pid_file);
    let deadline = Instant::now() + Duration::from_secs(10);
    while dove_os::process::alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(!dove_os::process::alive(pid), "the server outlived the task's turn");
    h.send(Command::Close);
    h.until("the session's end", |event| matches!(event, Event::Exited { .. }));
}

/// Writing scratch files in the session's temp folder asks nothing, even in
/// `ask` mode, and no guard calls it out of scope; a project file still asks.
#[test]
fn scratch_writes_need_no_approval() {
    use crate::tools::write::WriteTool;
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if results(ctx).is_empty() {
            let scratch = json!({ "path": "$TMPDIR/crosscheck.py", "content": "print(1)\n" });
            let project = json!({ "path": "notes.txt", "content": "x\n" });
            reply(sink, vec![call("w1", "write", scratch), call("w2", "write", project)], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("Done.")], StopReason::Stop);
        }
    });
    setup.config = Some(json!({ "approvals": { "mode": "ask" } }));
    setup.tools = Some(Box::new(|| vec![Arc::new(WriteTool) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(prompt("check it"));
    let Event::ApprovalRequested(asked) = h.until("approval", |e| matches!(e, Event::ApprovalRequested(_))) else {
        unreachable!()
    };
    assert!(asked.title.contains("notes.txt") || asked.detail.as_deref().is_some_and(|d| d.contains("notes.txt")), "{asked:?}");
    let deny = asked.options.iter().find(|o| o.kind == ApprovalKind::RejectOnce).unwrap().id.clone();
    h.send(Command::Respond { approval: asked.id.clone(), option: deny });
    h.until_status(Status::Done);
    assert_eq!(h.seen.iter().filter(|e| matches!(e, Event::ApprovalRequested(_))).count(), 1, "only the project file asked");
    let results = results(h.requests().last().unwrap());
    assert!(!results[0].2, "{}", results[0].1);
    assert_eq!(results[1], ("write".to_owned(), crate::approval::DENIED.to_owned(), true));
}

/// An edit outside the project asks on its request card (sheet 149755,
/// "Edit a file outside the project"); the out-of-scope guard leaves it to
/// you rather than discard it first.
#[test]
fn an_edit_outside_the_project_asks_before_any_guard() {
    use crate::tools::write::WriteTool;
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if results(ctx).is_empty() {
            let outside = json!({ "path": "../dove-outside-config.toml", "content": "[build]\njobs = 8\n" });
            reply(sink, vec![call("w1", "write", outside)], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("Done.")], StopReason::Stop);
        }
    });
    setup.config = Some(json!({ "approvals": { "mode": "write" } }));
    setup.tools = Some(Box::new(|| vec![Arc::new(WriteTool) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(prompt("use the faster linker"));
    let Event::ApprovalRequested(asked) = h.until("approval", |e| matches!(e, Event::ApprovalRequested(_))) else {
        unreachable!()
    };
    assert_eq!(asked.request.as_deref().map(|request| request.kind), Some(dove_agent_model::RequestKind::EditOutside), "{asked:?}");
    let deny = asked.options.iter().find(|o| o.kind == ApprovalKind::RejectOnce).unwrap().id.clone();
    h.send(Command::Respond { approval: asked.id.clone(), option: deny });
    h.until_status(Status::Done);
    let results = results(h.requests().last().unwrap());
    assert_eq!(results[0], ("write".to_owned(), crate::approval::DENIED.to_owned(), true));
}

/// A tool named `name` whose runs return `outputs` in turn (each failure
/// reads differently, so no loop guard sees the same one twice).
struct Canned {
    name: &'static str,
    outputs: &'static [&'static str],
    is_error: bool,
    runs: AtomicUsize,
}

impl Canned {
    fn tool(name: &'static str, outputs: &'static [&'static str], is_error: bool) -> Arc<dyn Tool> {
        Arc::new(Self { name, outputs, is_error, runs: AtomicUsize::new(0) })
    }
}

impl Tool for Canned {
    fn spec(&self) -> dove_llm::ToolSpec {
        dove_llm::ToolSpec {
            name: self.name.into(),
            description: "canned".into(),
            parameters: json!({ "type": "object", "properties": {} }),
            strict: false,
        }
    }

    fn tier(&self, _args: &Json) -> ToolTier {
        ToolTier { tier: Tier::Read, override_reason: None }
    }

    fn run(&self, _args: Json, _cx: &ToolCx) -> ToolOutput {
        let run = self.runs.fetch_add(1, Ordering::SeqCst);
        text_output(self.outputs[run % self.outputs.len()].to_owned(), self.is_error)
    }
}

fn effort_model() -> Model {
    let mut thinking = model();
    thinking.thinking = Some(dove_llm::ThinkingSpec {
        mode: dove_llm::ThinkingMode::Effort,
        efforts: vec![dove_llm::Effort::Low, dove_llm::Effort::Medium, dove_llm::Effort::High, dove_llm::Effort::Max],
        budgets: None,
    });
    thinking
}

/// The Auto entries of the branch: `(state, reason)`.
fn auto_entries(h: &Harness) -> Vec<(String, Option<String>)> {
    h.branch()
        .into_iter()
        .filter_map(|body| match body {
            EntryBody::Custom { custom_type, data } if custom_type == "dove_auto_effort" => Some((
                data["state"].as_str().unwrap_or_default().to_owned(),
                data.get("reason").and_then(Json::as_str).map(str::to_owned),
            )),
            _ => None,
        })
        .collect()
}

fn thinking_changes(h: &Harness) -> Vec<Option<dove_llm::Effort>> {
    h.branch()
        .into_iter()
        .filter_map(|body| match body {
            EntryBody::ThinkingLevelChange { level } => Some(level),
            _ => None,
        })
        .collect()
}

#[test]
fn an_auto_session_starts_low_and_goes_high_once_when_a_check_keeps_failing() {
    use dove_llm::Effort::{High, Low};
    let efforts = Arc::new(Mutex::new(Vec::new()));
    let seen = efforts.clone();
    let mut setup = Setup::new(move |ctx, opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        seen.lock().unwrap().push(opts.effort);
        let test = || call(&format!("b{}", results(ctx).len()), "bash", json!({ "command": "python -m pytest -q" }));
        let fix = || call(&format!("e{}", results(ctx).len()), "edit", json!({ "path": format!("a{}.py", results(ctx).len()) }));
        match results(ctx).iter().filter(|(name, ..)| name == "bash").count() {
            0 => reply(sink, vec![test()], StopReason::ToolUse),
            1..=3 => reply(sink, vec![fix(), test()], StopReason::ToolUse),
            _ => reply(sink, vec![text("It still fails; over to you.")], StopReason::Stop),
        }
    });
    setup.models = vec![effort_model()];
    setup.config = Some(json!({ "thinking": "auto", "approvals": { "mode": "yolo" } }));
    setup.tools = Some(Box::new(|| {
        const FAILURES: &[&str] = &[
            "FAILED test_a.py::test_x - AssertionError: alpha\n1 failed, 2 passed",
            "FAILED test_a.py::test_x - KeyError: beta\n1 failed, 2 passed",
            "FAILED test_a.py::test_y - TypeError: gamma\n1 failed, 2 passed",
            "FAILED test_b.py::test_z - ValueError: delta\n1 failed, 2 passed",
        ];
        vec![Canned::tool("bash", FAILURES, true), Canned::tool("edit", &["Edited one file", "Edited the file", "Edited again"], false)]
    }));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(prompt("make the tests pass"));
    h.until_status(Status::Done);

    // Low until the second failed fix, then high for good.
    assert_eq!(*efforts.lock().unwrap(), [Some(Low), Some(Low), Some(Low), Some(High), Some(High)]);
    assert_eq!(auto_entries(&h), [("on".to_owned(), None), ("escalated".to_owned(), Some("check-failing".to_owned()))]);
    assert_eq!(thinking_changes(&h), [Some(Low), Some(High)], "one switch, saved with the session");
    let shown: Vec<dove_agent_model::EffortInfo> = h
        .seen
        .iter()
        .filter_map(|event| match event {
            Event::Effort(info) => Some(info.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(shown.first().map(|info| (info.level.as_deref(), info.auto)), Some((Some("low"), true)));
    let last = shown.last().unwrap();
    assert_eq!(last.level.as_deref(), Some("high"));
    assert!(last.escalated.as_deref().is_some_and(|why| why.contains("pytest")), "{last:?}");
    assert!(h.notices(NoticeLevel::Info).iter().any(|notice| notice.starts_with("Thinking harder from here (high)")));
}

#[test]
fn helpers_think_as_hard_as_an_auto_lead_does_when_they_start() {
    use dove_llm::Effort::{High, Low};
    let efforts = Arc::new(Mutex::new(Vec::new()));
    let seen = efforts.clone();
    let mut setup = Setup::new(move |ctx, opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let texts = user_texts(ctx);
        if let Some(assignment) = texts.first().and_then(|first| first.strip_prefix("Your assignment:\n\n")) {
            seen.lock().unwrap().push((assignment.to_owned(), opts.effort));
            reply(sink, vec![call(&format!("y-{assignment}"), "yield", json!({ "result": "done" }))], StopReason::ToolUse);
            return;
        }
        seen.lock().unwrap().push(("lead".to_owned(), opts.effort));
        let task = if texts.len() == 1 { "first" } else { "second" };
        if matches!(ctx.messages.last(), Some(Message::ToolResult(_))) {
            // Saying it is stuck once it went high changes nothing.
            let answer = if task == "second" { "I'm stuck on the parser; the helper changed nothing." } else { "Done." };
            reply(sink, vec![text(answer)], StopReason::Stop);
        } else {
            let tasks = json!({ "context": "", "blocking": true, "tasks": [{ "task": task }] });
            reply(sink, vec![call(&format!("t-{task}"), "task", tasks)], StopReason::ToolUse);
        }
    });
    setup.models = vec![effort_model()];
    // `flock --effort auto` over a configured level.
    setup.config = Some(json!({ "thinking": "max" }));
    setup.overrides = Overrides { thinking: Some(crate::runtime::Thinking::Auto), ..Overrides::default() };
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(prompt("rename the module"));
    h.until_status(Status::Done);
    h.send(prompt("This is a hard bug; think deeply before you change anything."));
    h.until_status(Status::Done);

    let efforts = efforts.lock().unwrap().clone();
    let of = |who: &str| efforts.iter().filter(|(name, _)| name == who).map(|(_, effort)| *effort).collect::<Vec<_>>();
    assert_eq!(of("first"), [Some(Low)], "a helper started while the lead was low");
    assert_eq!(of("second"), [Some(High)], "a helper started after it went high");
    assert_eq!(of("lead"), [Some(Low), Some(Low), Some(High), Some(High)]);
    assert_eq!(auto_entries(&h), [("on".to_owned(), None), ("escalated".to_owned(), Some("user-asked".to_owned()))]);
    assert_eq!(thinking_changes(&h), [Some(Low), Some(High)]);
}

/// An Auto lead at `low` hands out two tasks: one the lead marks `high`
/// (the Discord run's WebClient ran all its requests at high that way),
/// one with no effort. Both start at the lead's `low` and run their own
/// Auto; the one that says it is stuck goes high for itself, the lead
/// stays low.
fn auto_helpers(config: Json) -> Vec<(String, Option<dove_llm::Effort>)> {
    let efforts = Arc::new(Mutex::new(Vec::new()));
    let seen = efforts.clone();
    let mut setup = Setup::new(move |ctx, opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let texts = user_texts(ctx);
        let replied = ctx.messages.iter().any(|message| matches!(message, Message::Assistant(_)));
        if let Some(assignment) = texts.first().and_then(|first| first.strip_prefix("Your assignment:\n\n")) {
            seen.lock().unwrap().push((assignment.to_owned(), opts.effort));
            if assignment == "client" && !replied {
                reply(sink, vec![text("I'm stuck: the protocol isn't in the context.")], StopReason::Stop);
            } else {
                reply(sink, vec![call(&format!("y-{assignment}"), "yield", json!({ "result": "done" }))], StopReason::ToolUse);
            }
            return;
        }
        seen.lock().unwrap().push(("lead".to_owned(), opts.effort));
        if replied {
            reply(sink, vec![text("Both done.")], StopReason::Stop);
        } else {
            let tasks = json!({ "context": "", "blocking": true, "tasks": [
                { "name": "Client", "task": "client", "effort": "high" },
                { "name": "Docs", "task": "docs" },
            ]});
            reply(sink, vec![call("t1", "task", tasks)], StopReason::ToolUse);
        }
    });
    setup.models = vec![effort_model()];
    setup.config = Some(config);
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(prompt("build the chat client and its docs"));
    h.until_status(Status::Done);
    
    efforts.lock().unwrap().clone()
}

#[test]
fn an_auto_leads_helpers_ask_no_more_than_it_thinks_and_run_their_own_auto() {
    use dove_llm::Effort::{High, Low};
    let efforts = auto_helpers(json!({ "thinking": "auto" }));
    let of = |who: &str| efforts.iter().filter(|(name, _)| name == who).map(|(_, effort)| *effort).collect::<Vec<_>>();
    assert_eq!(of("client"), [Some(Low), Some(High)], "capped at the lead's low, then its own escalation");
    assert_eq!(of("docs"), [Some(Low)]);
    assert_eq!(of("lead"), [Some(Low), Some(Low)], "a helper's escalation is its own");
}

#[test]
fn an_effort_the_user_pinned_holds_under_auto() {
    use dove_llm::Effort::{Low, Max};
    // The worker role's configured `:max` is the user's, not the lead's choice.
    let efforts = auto_helpers(json!({ "thinking": "auto", "roles": { "worker": "fake/m1:max" } }));
    let of = |who: &str| efforts.iter().filter(|(name, _)| name == who).map(|(_, effort)| *effort).collect::<Vec<_>>();
    assert_eq!(of("docs"), [Some(Max)]);
    assert_eq!(of("client"), [Some(Max), Some(Max)], "pinned: no Auto of its own");
    assert_eq!(of("lead"), [Some(Low), Some(Low)]);
}

#[path = "edit_tests.rs"]
mod edit_tests;

#[path = "resume_tests.rs"]
mod resume_tests;

#[path = "team_tests.rs"]
mod team_tests;

/// Stop under a running command kills it (its whole process tree: the call
/// returns long before its `sleep` would end), the model reads that the
/// user stopped it with what it printed, and the turn goes on.
#[test]
fn stopping_one_command_kills_it_and_the_turn_goes_on() {
    use crate::tools::bash::{BashTool, ShellKind, shell};
    if shell().kind != ShellKind::Bash {
        return;
    }
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if results(ctx).is_empty() {
            let command = json!({ "command": "echo started; sleep 60; echo never" });
            reply(sink, vec![call("b1", "bash", command)], StopReason::ToolUse);
        } else {
            reply(sink, vec![text("Went on.")], StopReason::Stop);
        }
    });
    setup.config = Some(json!({ "approvals": { "mode": "yolo" } }));
    setup.tools = Some(Box::new(|| vec![Arc::new(BashTool) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "run it".into(), attachments: Vec::new() });
    let Event::ItemUpdated(Item::Tool(running)) = h.until("its first output", |event| {
        matches!(event, Event::ItemUpdated(Item::Tool(call)) if call.status == ToolStatus::Running && call.output.contains("started"))
    }) else {
        unreachable!()
    };
    let stopped_at = Instant::now();
    h.send(Command::StopCall { agent: None, item: running.id.clone() });
    h.until_status(Status::Done);
    assert!(stopped_at.elapsed() < Duration::from_secs(20), "the command was killed, not waited out");
    let requests = h.requests();
    let (tool, shown, failed) = results(requests.last().unwrap()).remove(0);
    assert_eq!(tool, "bash");
    assert!(failed);
    assert!(shown.starts_with("Interrupted: the user stopped this command while it was running; your turn goes on."), "{shown}");
    assert!(shown.contains("started") && !shown.contains("never") && !shown.contains("[Cancelled]"), "{shown}");
    // The item reads as stopped by the user, and the turn answered after it.
    let last = h.tool_items().into_iter().rev().find(|call| call.id == running.id).unwrap();
    assert_eq!(last.status, ToolStatus::Failed);
    assert!(last.output.starts_with("Interrupted: the user stopped"), "{}", last.output);
    assert_eq!(requests.iter().filter(|ctx| !is_title(ctx)).count(), 2, "the model was asked again after the stop");
}

/// A model that keeps looping ends its turn where an app would pause: the
/// loop is not an outage to wait out and send again.
#[test]
fn a_model_that_keeps_looping_ends_its_turn_without_a_pause() {
    let loop_error = "Thinking loop detected: the model repeated near-identical content (x). Treating as a stream stall and retrying.";
    let mut setup = Setup::new(move |ctx, _opts, sink| {
        if !title_reply(ctx, sink) {
            let _ = sink(StreamEvent::Done(message(Vec::new(), StopReason::Error, Some(loop_error))));
        }
    });
    setup.retry_delay = Some(Arc::new(|_| Duration::from_millis(5)));
    setup.pause_on_trouble = true;
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "fix it".into(), attachments: Vec::new() });
    h.until("failed", |event| matches!(event, Event::Status(Status::Failed(error)) if error.starts_with("Thinking loop detected")));
    assert!(!h.seen.iter().any(|e| matches!(e, Event::ApprovalRequested(asked) if asked.id.contains("pause-"))), "paused on a loop");
    assert_eq!(h.requests().iter().filter(|ctx| !is_title(ctx)).count(), 3, "the first try and two resamples");
}

/// A provider that answers every request with the same server error while
/// its host answers: the paused request goes again by itself a few times,
/// once each, then waits for you instead of being sent without end.
#[test]
fn an_outage_that_never_clears_is_sent_again_only_so_often() {
    // The provider's host answers (404) through the HTTP client.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut buf = [0u8; 4096];
            let _ = std::io::Read::read(&mut stream, &mut buf);
            let _ = std::io::Write::write_all(&mut stream, b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    });
    let up = Arc::new(AtomicBool::new(false));
    let answers = up.clone();
    let mut setup = Setup::new(move |ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if answers.load(Ordering::SeqCst) {
            reply(sink, vec![text("Back.")], StopReason::Stop);
        } else {
            let _ = sink(StreamEvent::Done(message(Vec::new(), StopReason::Error, Some("HTTP 503: service unavailable"))));
        }
    });
    setup.retry_delay = Some(Arc::new(|_| Duration::from_millis(1)));
    setup.pause_on_trouble = true;
    setup.try_every = Some(Duration::from_millis(20));
    setup.models = vec![Model { base_url: base_url.into(), ..model() }];
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "hello".into(), attachments: Vec::new() });
    h.until("the last pause", |e| matches!(e, Event::ItemAdded(Item::Notice { text, .. }) if text.starts_with("Tried again 3 times")));
    let sent = |h: &Harness| h.requests().iter().filter(|ctx| !is_title(ctx)).count();
    let tries = dove_llm::http::MAX_RETRIES as usize + 1;
    assert_eq!(sent(&h), tries + 3, "the retries, then one request for each of three resumes");
    // It waits for you: the request goes no more.
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(sent(&h), tries + 3);
    // Try again still sends it.
    up.store(true, Ordering::SeqCst);
    h.send(Command::Resume);
    h.until_status(Status::Done);
    assert_eq!(sent(&h), tries + 4);
}

/// A permission changed in Settings › Agents (config.json) reaches a
/// running session from its next tool call, not only the mode.
#[test]
fn a_permission_change_reaches_the_running_session() {
    let runs = Arc::new(AtomicUsize::new(0));
    let tool_runs = runs.clone();
    let mut setup = Setup::new(move |ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        if matches!(ctx.messages.last(), Some(Message::ToolResult(_))) {
            reply(sink, vec![text("done")], StopReason::Stop);
        } else {
            let n = user_texts(ctx).len();
            reply(sink, vec![call(&format!("rm-{n}"), "bash", json!({ "command": "rm notes.txt" }))], StopReason::ToolUse);
        }
    });
    setup.config = Some(json!({ "approvals": { "mode": "ask", "delete": "allow" } }));
    setup.tools = Some(Box::new(move || vec![Arc::new(RunTool { runs: tool_runs.clone() }) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "one".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    assert_eq!(runs.load(Ordering::SeqCst), 1, "deleting is allowed");

    // "Deleting files" set to Never while the session is open.
    std::thread::sleep(Duration::from_millis(20));
    let config = json!({ "approvals": { "mode": "ask", "delete": "deny" } });
    std::fs::write(h.dir.join("agent").join("config.json"), config.to_string()).unwrap();
    h.send(Command::Prompt { text: "two".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    assert_eq!(runs.load(Ordering::SeqCst), 1, "the new Never refused it");
    assert!(!h.seen.iter().any(|e| matches!(e, Event::ApprovalRequested(_))), "nothing asked");
}

/// A `read`-named tool that takes `0.5 s` and doesn't hear a stop: a
/// command still ending after the turn was stopped.
struct DeafTool;

impl Tool for DeafTool {
    fn spec(&self) -> dove_llm::ToolSpec {
        ReadTool { gate: None }.spec()
    }

    fn tier(&self, _args: &Json) -> ToolTier {
        ToolTier { tier: Tier::Read, override_reason: None }
    }

    fn run(&self, _args: Json, cx: &ToolCx) -> ToolOutput {
        (cx.progress)("reading…");
        std::thread::sleep(Duration::from_millis(500));
        text_output("read".into(), false)
    }
}

/// Retry or Save and resend while a tool runs stop the turn and rewind at
/// once: the rewind is made when the turn is over, not refused.
#[test]
fn a_rewind_sent_as_the_turn_stops_is_made_once_it_is_over() {
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let users = user_texts(ctx);
        if users.len() == 2 && !matches!(ctx.messages.last(), Some(Message::ToolResult(_))) {
            reply(sink, vec![call("r1", "read", json!({ "path": "slow.txt" }))], StopReason::ToolUse);
        } else {
            reply(sink, vec![text(&format!("re: {}", users.last().unwrap()))], StopReason::Stop);
        }
    });
    setup.tools = Some(Box::new(|| vec![Arc::new(DeafTool) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "first".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    h.send(Command::Prompt { text: "second".into(), attachments: Vec::new() });
    h.until("the tool to start", |e| matches!(e, Event::ItemUpdated(Item::Tool(call)) if call.status == ToolStatus::Running));
    h.send(Command::Cancel);
    h.send(Command::Rewind { user_index: 1, files_undone: true });
    let rewound = h.until("rewound", |event| matches!(event, Event::Rewound { .. }));
    assert!(matches!(rewound, Event::Rewound { user_index: 1, text } if text == "second"));
    assert!(h.notices(NoticeLevel::Warning).iter().all(|text| !text.starts_with("Can't rewind")), "{:?}", h.notices(NoticeLevel::Warning));
    h.send(Command::Prompt { text: "third".into(), attachments: Vec::new() });
    h.until_status(Status::Done);
    assert_eq!(user_texts(&h.requests().pop().unwrap()), ["first", "third"]);
}

/// A request that offers no grant for the rest of the session (a
/// dangerous command) allows only that call, whatever answer comes back.
#[test]
fn a_grant_the_request_did_not_offer_allows_the_call_once() {
    let runs = Arc::new(AtomicUsize::new(0));
    let tool_runs = runs.clone();
    let mut setup = Setup::new(|ctx, _opts, sink| {
        if title_reply(ctx, sink) {
            return;
        }
        let commands = ["rm -rf /scratch-of-this-test", "make deploy"];
        let done = results(ctx).len();
        match commands.get(done) {
            Some(command) => reply(sink, vec![call(&format!("c{done}"), "bash", json!({ "command": command }))], StopReason::ToolUse),
            None => reply(sink, vec![text("done")], StopReason::Stop),
        }
    });
    setup.config = Some(json!({ "approvals": { "mode": "write" } }));
    setup.tools = Some(Box::new(move || vec![Arc::new(RunTool { runs: tool_runs.clone() }) as Arc<dyn Tool>]));
    let mut h = Harness::start(setup);
    h.until_status(Status::Idle);
    h.send(Command::Prompt { text: "go".into(), attachments: Vec::new() });
    let Event::ApprovalRequested(critical) = h.until("a request", |e| matches!(e, Event::ApprovalRequested(_))) else { unreachable!() };
    assert!(critical.options.iter().all(|option| option.kind != ApprovalKind::AllowAlways), "no grant offered");
    h.send(Command::Respond { approval: critical.id.clone(), option: crate::approval::ALLOW_ALWAYS.into() });
    let next = h.until("the next request", |e| matches!(e, Event::ApprovalRequested(_) | Event::Status(Status::Done)));
    let Event::ApprovalRequested(deploy) = next else { panic!("the next command ran unasked") };
    h.send(Command::Respond { approval: deploy.id.clone(), option: crate::approval::REJECT_ONCE.into() });
    h.until_status(Status::Done);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}
