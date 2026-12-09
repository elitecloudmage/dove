//! Spending (frame 155504 "Settings · Spending" and the sheet 156515):
//! what agents cost, worked out from each answer's usage and its
//! provider's published prices (or a price you set for a model Dove
//! doesn't know; models on this computer are free), summed by day, week,
//! month, model, flow and project; and the limits: a daily limit across
//! everything, a limit per task, what happens when one is reached, and a
//! heads-up at a share of the daily limit. All of it stays on this
//! computer.
//!
//! The answers are read from the session store ([`refresh`]) after each
//! turn; the limits are kept by [`crate::tasks::budget`] (it holds tasks)
//! and told through [`crate::notify`].

pub mod estimate;
pub mod page;
pub mod popover;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

use chrono::{DateTime, Datelike as _, Days, Local, LocalResult, NaiveDate, TimeZone as _};
use gpui_kit::*;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    notify::{self, Kind, Notice},
    settings::store::{self, Scope},
};

/// The settings' ids.
pub mod ids {
    /// Dollars a day across every task and project; 0: none.
    pub const DAILY: &str = "spend.daily_limit";
    /// Dollars one task may spend; 0: none.
    pub const TASK: &str = "spend.task_limit";
    /// "pause" or "tell".
    pub const REACHED: &str = "spend.reached";
    /// The heads-up, in percent of the daily limit.
    pub const WARN: &str = "spend.warn_at";
    /// "default" or "mine": whose price counts for a model with both.
    pub const PRICE_LIST: &str = "spend.price_list";
    /// Prices you set: `{"provider/model": {"input": 0.9, "output": 0.9, "free": false}}`, per 1M tokens.
    pub const PRICES: &str = "spend.prices";
    /// "Raise for today": `{"day": "2026-03-10", "by": 5.0}`.
    pub const RAISED: &str = "spend.raised";
    /// Clear history: answers before this (ms) aren't counted.
    pub const SINCE: &str = "spend.since";
}

/// A price you set for a model, per million tokens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Price {
    #[serde(default)]
    pub input: f64,
    #[serde(default)]
    pub output: f64,
    /// It runs on your own machine.
    #[serde(default)]
    pub free: bool,
}

/// One answer, priced.
#[derive(Clone, Debug, PartialEq)]
pub struct Use {
    pub at: DateTime<Local>,
    pub task: String,
    pub title: String,
    /// The task's folder.
    pub cwd: String,
    pub flow: Option<String>,
    pub provider: String,
    pub model: String,
    pub tokens: u64,
    pub cost: f64,
    /// Nothing to pay: a model on this computer, or one you marked free.
    pub free: bool,
    /// No price known: counted as $0.
    pub unknown: bool,
}

/// What an answer cost: its own price, yours where you set one (for a
/// model Dove has no price for, or every model when your prices come
/// first), nothing on this computer.
pub fn price(
    record: &dove_agent::session::store::UsageRecord,
    prices: &HashMap<String, Price>,
    mine_first: bool,
    local: bool,
) -> (f64, bool, bool) {
    if local {
        return (0., true, false);
    }
    let tokens = record.input + record.output + record.cache_read + record.cache_write;
    let mine = prices.get(&format!("{}/{}", record.provider, record.model));
    match mine {
        Some(price) if price.free => (0., true, false),
        Some(price) if mine_first || record.cost <= 0. => {
            let cost = (record.input + record.cache_write) as f64 * price.input / 1e6 + record.output as f64 * price.output / 1e6
                + record.cache_read as f64 * price.input / 10. / 1e6;
            (cost, false, false)
        }
        _ => (record.cost.max(0.), false, record.cost <= 0. && tokens > 0),
    }
}

/// What was decided about one task's limit. Kept across restarts by its
/// saved session's id ([`KEPT`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskLimit {
    /// Its own limit ("Start with $3"); `None`: Settings'.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    /// "Let it go on": past its limit for good.
    #[serde(default)]
    pub let_go: bool,
    /// Told it reached its limit.
    #[serde(default)]
    pub told: bool,
}

/// The file under dove's data folder that keeps [`TaskLimit`]s by session id.
const KEPT: &str = "spend-tasks.json";

/// What was read, and what has been said about it today.
#[derive(Default)]
pub struct Spend {
    pub uses: Vec<Use>,
    pub read: bool,
    warned: Option<NaiveDate>,
    reached: Option<NaiveDate>,
    /// What was decided about the open tasks' limits.
    tasks: HashMap<EntityId, TaskLimit>,
    /// What was decided about tasks with a saved session, by its id (read
    /// from [`KEPT`] at start).
    kept: HashMap<String, TaskLimit>,
    /// Each open task's cost as it reported it when the last read began:
    /// what it spent beyond that is not read yet.
    marks: HashMap<EntityId, f64>,
}

impl Global for Spend {}

/// The answers read (empty until the first read).
pub fn uses(cx: &App) -> &[Use] {
    cx.try_global::<Spend>().map_or(&[], |spend| spend.uses.as_slice())
}

/// Midnight starting `day`, local time.
pub fn day_start(day: NaiveDate) -> DateTime<Local> {
    match Local.from_local_datetime(&day.and_hms_opt(0, 0, 0).unwrap_or_default()) {
        LocalResult::Single(at) | LocalResult::Ambiguous(at, _) => at,
        // Midnight skipped by a clock change: the day began at 1 am.
        LocalResult::None => Local.from_local_datetime(&day.and_hms_opt(1, 0, 0).unwrap_or_default()).earliest().unwrap_or_else(Local::now),
    }
}

/// The first of last month: how far back the page looks ("February was").
pub fn read_from(now: DateTime<Local>) -> NaiveDate {
    let first = now.date_naive().with_day(1).unwrap_or(now.date_naive());
    let previous = first.checked_sub_months(chrono::Months::new(1)).unwrap_or(first);
    // The chart's 30 days reach back further early in a month.
    previous.min(now.date_naive() - Days::new(84))
}

/// Read the answers again, off the UI thread; then the limits are looked at.
pub fn refresh(cx: &mut App) {
    cx.default_global::<Spend>();
    let now = Local::now();
    let since: i64 = store::get(ids::SINCE, None);
    let from = day_start(read_from(now)).timestamp_millis().max(since);
    // Before the read: what a task spends from here on is not in it.
    let marks: HashMap<EntityId, f64> = crate::agents::AgentStore::read_global(cx)
        .sessions()
        .iter()
        .map(|session| (session.entity_id(), live_cost(session.read(cx))))
        .collect();
    let read = cx.background_executor().spawn(async move { dove_agents::native::sessions().and_then(|sessions| sessions.usage_since(from)) });
    cx.spawn(async move |cx| match read.await {
        Ok(records) => cx.update(|cx| {
            let prices = prices(cx);
            let mine_first = store::get::<String>(ids::PRICE_LIST, None) == "mine";
            let uses: Vec<Use> = records
                .into_iter()
                .filter_map(|record| {
                    let at = Local.timestamp_millis_opt(record.at_ms).single()?;
                    let local = crate::ai::is_local_provider(&record.provider);
                    let (cost, free, unknown) = price(&record, &prices, mine_first, local);
                    Some(Use {
                        at,
                        title: record.title.clone().filter(|title| !title.trim().is_empty()).unwrap_or_else(|| "Untitled task".into()),
                        task: record.task,
                        cwd: record.cwd,
                        flow: record.flow.map(|(id, name)| if name.is_empty() { id } else { name }),
                        tokens: record.input + record.output + record.cache_read + record.cache_write,
                        provider: record.provider,
                        model: record.model,
                        cost,
                        free,
                        unknown,
                    })
                })
                .collect();
            let spend = cx.default_global::<Spend>();
            spend.uses = uses;
            spend.read = true;
            spend.marks = marks;
            crate::ai::budget::spend_read(cx);
            check(cx);
            cx.refresh_windows();
        }),
        Err(error) => log::warn!("reading what agents spent: {error:#}"),
    })
    .detach();
}

/// Your prices.
pub fn prices(_: &App) -> HashMap<String, Price> {
    store::get(ids::PRICES, None)
}

pub fn set_price(model: &str, price: Option<Price>, cx: &mut App) {
    let mut all: HashMap<String, Price> = store::get(ids::PRICES, None);
    match price {
        Some(price) => all.insert(model.to_string(), price),
        None => all.remove(model),
    };
    store::set(ids::PRICES, &Scope::User, (!all.is_empty()).then(|| json!(all)), cx);
    refresh(cx);
}

/// Dollars a setting holds; `None` for 0 (no limit).
fn dollars(id: &str) -> Option<f64> {
    let value: f64 = store::get(id, None);
    (value > 0.).then_some(value)
}

/// "Raise for today".
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Raised {
    day: String,
    by: f64,
}

/// Today's daily limit: the setting's, raised for today when asked.
pub fn daily_limit(_: &App) -> Option<f64> {
    let limit = dollars(ids::DAILY)?;
    let raised: Option<Raised> = store::get(ids::RAISED, None);
    let today = Local::now().date_naive().to_string();
    Some(limit + raised.filter(|raised| raised.day == today).map_or(0., |raised| raised.by))
}

/// The daily limit as set (not raised).
pub fn daily_setting() -> Option<f64> {
    dollars(ids::DAILY)
}

pub fn task_limit(_: &App) -> Option<f64> {
    dollars(ids::TASK)
}

/// What was decided about `task`'s limit: this run's, else what was kept
/// for its saved session.
pub fn decided(task: &Entity<crate::agents::AgentSession>, cx: &App) -> TaskLimit {
    let Some(spend) = cx.try_global::<Spend>() else { return TaskLimit::default() };
    spend
        .tasks
        .get(&task.entity_id())
        .copied()
        .or_else(|| task.read(cx).session_id().and_then(|id| spend.kept.get(&**id).copied()))
        .unwrap_or_default()
}

/// Decide about `task`'s limit, and keep it.
fn decide(task: &Entity<crate::agents::AgentSession>, change: impl FnOnce(&mut TaskLimit), cx: &mut App) {
    let mut now = decided(task, cx);
    change(&mut now);
    cx.default_global::<Spend>().tasks.insert(task.entity_id(), now);
    keep(task, cx);
}

/// Keep what was decided about `task` once it has a saved session (a
/// limit is given before the first prompt, which makes the session).
pub fn keep(task: &Entity<crate::agents::AgentSession>, cx: &mut App) {
    let Some(id) = task.read(cx).session_id().cloned() else { return };
    let spend = cx.default_global::<Spend>();
    let Some(now) = spend.tasks.get(&task.entity_id()).copied() else { return };
    if spend.kept.get(&*id) == Some(&now) {
        return;
    }
    spend.kept.insert(id.to_string(), now);
    if let Some(path) = kept_path() {
        save_kept(&path, &spend.kept);
    }
}

fn kept_path() -> Option<PathBuf> {
    dove_home::data_local_dir().map(|dir| dir.join("dove").join(KEPT))
}

fn load_kept(path: &Path) -> HashMap<String, TaskLimit> {
    std::fs::read_to_string(path).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
}

fn save_kept(path: &Path, kept: &HashMap<String, TaskLimit>) {
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(path, serde_json::to_string(kept).unwrap_or_default()));
    if let Err(err) = written {
        log::warn!("couldn't keep the tasks' spending limits: {err}");
    }
}

/// `task`'s limit: its own when it was started with one, else Settings'.
pub fn limit_of(task: &Entity<crate::agents::AgentSession>, cx: &App) -> Option<f64> {
    decided(task, cx).limit.or_else(|| task_limit(cx))
}

/// Give `task` a limit of its own (the estimate's "Start with $3").
pub fn set_limit_of(task: &Entity<crate::agents::AgentSession>, limit: f64, cx: &mut App) {
    decide(task, |decided| decided.limit = Some(limit), cx);
}

/// "Let it go on": `task` goes on past its limit for good.
pub fn let_go_past_limit(task: &Entity<crate::agents::AgentSession>, cx: &mut App) {
    decide(task, |decided| decided.let_go = true, cx);
}

/// Whether reaching a limit pauses (else it only tells).
pub fn pauses(_: &App) -> bool {
    store::get::<String>(ids::REACHED, None) != "tell"
}

/// "Raise for today": today's limit goes up by the daily limit once more.
pub fn raise_for_today(cx: &mut App) {
    let Some(limit) = dollars(ids::DAILY) else { return };
    let today = Local::now().date_naive().to_string();
    let raised: Option<Raised> = store::get(ids::RAISED, None);
    let by = raised.filter(|raised| raised.day == today).map_or(0., |raised| raised.by) + limit;
    store::set(ids::RAISED, &Scope::User, Some(json!(Raised { day: today, by })), cx);
    let spend = cx.default_global::<Spend>();
    spend.warned = None;
    spend.reached = None;
    cx.refresh_windows();
}

/// Spent today: the answers read, and what the open tasks spent since.
pub fn today(cx: &App) -> f64 {
    total(uses(cx), Local::now().date_naive(), Local::now().date_naive()) + unread(cx)
}

/// What `session`'s task and its agents cost so far, as they report it.
pub fn live_cost(session: &crate::agents::AgentSession) -> f64 {
    task_cost(session).unwrap_or(0.)
}

/// What `session`'s task cost: its lead's own and its agents'; `None`
/// while none of them said.
pub fn task_cost(session: &crate::agents::AgentSession) -> Option<f64> {
    cost_of(session.usage().cost_usd, session.subagents().iter().map(|agent| agent.usage.cost_usd))
}

/// The lead's own cost and its agents', added up.
fn cost_of(lead: Option<f64>, agents: impl IntoIterator<Item = Option<f64>>) -> Option<f64> {
    agents.into_iter().fold(lead, |sum, agent| match (sum, agent) {
        (Some(sum), Some(agent)) => Some(sum + agent),
        (sum, agent) => sum.or(agent),
    })
}

/// What the tasks at work spent beyond the answers read: since the last
/// read began. Answers are read again when a turn starts and ends, so a
/// long turn (a flow's run) would otherwise stay out of today's total, and
/// never reach the daily limit, until it ends. Only what is new counts: a
/// task's earlier cost (an earlier day, history cleared) is not today's.
/// Free models count nothing, as the read prices them.
fn unread(cx: &App) -> f64 {
    let Some(spend) = cx.try_global::<Spend>().filter(|spend| spend.read) else { return 0. };
    crate::agents::AgentStore::read_global(cx)
        .sessions()
        .iter()
        .filter(|session| session.read(cx).is_working() && crate::tasks::budget::paid(session.read(cx), cx))
        .map(|session| since_read(live_cost(session.read(cx)), spend.marks.get(&session.entity_id()).copied()))
        .sum()
}

/// What a task that reports `live` spent since the read that marked it at
/// `mark` (none: it started after).
fn since_read(live: f64, mark: Option<f64>) -> f64 {
    (live - mark.unwrap_or(0.)).max(0.)
}

/// Whether today's spend reached the daily limit.
pub fn daily_reached(cx: &App) -> bool {
    daily_limit(cx).is_some_and(|limit| today(cx) >= limit)
}

/// This month so far; `None` until read.
pub fn month_total(cx: &App) -> Option<f64> {
    let spend = cx.try_global::<Spend>().filter(|spend| spend.read)?;
    Some(months(&spend.uses, Local::now().date_naive()).0)
}

/// How many models answered on `day` with no price known: their answers
/// count as $0, so today's total and the daily limit leave them out.
pub fn unpriced(uses: &[Use], day: NaiveDate) -> usize {
    let models: HashSet<(&str, &str)> =
        uses.iter().filter(|used| used.unknown && used.at.date_naive() == day).map(|used| (used.provider.as_str(), used.model.as_str())).collect();
    models.len()
}

/// [`unpriced`] today.
pub fn unpriced_today(cx: &App) -> usize {
    unpriced(uses(cx), Local::now().date_naive())
}

/// "1 model not priced", "2 models not priced".
pub fn not_priced(count: usize) -> String {
    format!("{count} model{} not priced", if count == 1 { "" } else { "s" })
}

/// What `uses` cost from day `from` to day `to`, both included.
pub fn total(uses: &[Use], from: NaiveDate, to: NaiveDate) -> f64 {
    uses.iter().filter(|used| (from..=to).contains(&used.at.date_naive())).map(|used| used.cost).sum::<f64>() + 0.
}

/// The `n` days up to `today`, each with what it cost.
pub fn days(uses: &[Use], today: NaiveDate, n: u64) -> Vec<(NaiveDate, f64)> {
    let first = today - Days::new(n.saturating_sub(1));
    let mut by_day: BTreeMap<NaiveDate, f64> = (0..n).map(|ix| (first + Days::new(ix), 0.)).collect();
    for used in uses {
        if let Some(cost) = by_day.get_mut(&used.at.date_naive()) {
            *cost += used.cost;
        }
    }
    by_day.into_iter().collect()
}

/// The `n` weeks (Monday first) up to `today`'s, each with its Monday and
/// what it cost.
pub fn weeks(uses: &[Use], today: NaiveDate, n: u64) -> Vec<(NaiveDate, f64)> {
    let monday = week_start(today);
    let first = monday - Days::new(7 * n.saturating_sub(1));
    (0..n)
        .map(|ix| {
            let start = first + Days::new(7 * ix);
            (start, total(uses, start, start + Days::new(6)))
        })
        .collect()
}

pub fn week_start(day: NaiveDate) -> NaiveDate {
    day - Days::new(u64::from(day.weekday().num_days_from_monday()))
}

/// This week so far: what it cost, its days and tasks.
pub fn this_week(uses: &[Use], today: NaiveDate) -> (f64, u32, usize) {
    let monday = week_start(today);
    let tasks: HashSet<&str> = uses.iter().filter(|used| used.at.date_naive() >= monday).map(|used| used.task.as_str()).collect();
    (total(uses, monday, today), today.weekday().num_days_from_monday() + 1, tasks.len())
}

/// This month so far and all of last month.
pub fn months(uses: &[Use], today: NaiveDate) -> (f64, f64) {
    let first = today.with_day(1).unwrap_or(today);
    let previous = first.checked_sub_months(chrono::Months::new(1)).unwrap_or(first);
    (total(uses, first, today), total(uses, previous, first - Days::new(1)))
}

/// One line of "Where it went this month".
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub name: String,
    /// The provider (Models), or none.
    pub provider: Option<String>,
    pub tokens: u64,
    /// Tasks (or runs) it covers.
    pub tasks: usize,
    pub cost: f64,
    pub free: bool,
    /// No price known for it.
    pub unknown: bool,
}

/// What `key` groups this month's answers by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum By {
    Models,
    Flows,
    Projects,
}

/// The default team's name in By flow: tasks run without a flow of their own.
pub const DEFAULT_TEAM: &str = "Default team";

/// This month's answers grouped `by`, the costliest first.
pub fn breakdown(uses: &[Use], today: NaiveDate, by: By) -> Vec<Line> {
    let first = today.with_day(1).unwrap_or(today);
    let mut lines: Vec<(Line, HashSet<String>)> = Vec::new();
    for used in uses.iter().filter(|used| used.at.date_naive() >= first) {
        let (name, provider) = match by {
            By::Models => (used.model.clone(), Some(used.provider.clone())),
            By::Flows => (used.flow.clone().unwrap_or_else(|| DEFAULT_TEAM.into()), None),
            By::Projects => (project_name(&used.cwd), None),
        };
        let ix = match lines.iter().position(|(line, _)| line.name == name && line.provider == provider) {
            Some(ix) => ix,
            None => {
                lines.push((Line { name, provider, tokens: 0, tasks: 0, cost: 0., free: true, unknown: false }, HashSet::new()));
                lines.len() - 1
            }
        };
        let (line, tasks) = &mut lines[ix];
        line.tokens += used.tokens;
        line.cost += used.cost;
        line.free &= used.free;
        line.unknown |= used.unknown;
        tasks.insert(used.task.clone());
    }
    let mut lines: Vec<Line> = lines.into_iter().map(|(line, tasks)| Line { tasks: tasks.len(), ..line }).collect();
    lines.sort_by(|a, b| b.cost.total_cmp(&a.cost).then(b.tokens.cmp(&a.tokens)));
    lines
}

/// A project by its folder (a task's worktree counts as the project it
/// was made from when its path says so: `…/dove/.dove/worktrees/x`).
pub fn project_name(cwd: &str) -> String {
    let path = std::path::Path::new(cwd);
    let parts: Vec<String> = path.components().map(|part| part.as_os_str().to_string_lossy().to_string()).collect();
    if let Some(ix) = parts.iter().position(|part| part == ".dove" || part == "worktrees")
        && ix > 0
    {
        return parts[ix - 1].clone();
    }
    parts.last().cloned().unwrap_or_default()
}

/// Today's tasks, the costliest first: (task, title, flow, cost).
pub fn tasks_today(uses: &[Use], today: NaiveDate) -> Vec<(String, String, bool, f64)> {
    let mut tasks: Vec<(String, String, bool, f64)> = Vec::new();
    for used in uses.iter().filter(|used| used.at.date_naive() == today) {
        match tasks.iter_mut().find(|(task, ..)| *task == used.task) {
            Some(task) => task.3 += used.cost,
            None => tasks.push((used.task.clone(), used.title.clone(), used.flow.is_some(), used.cost)),
        }
    }
    tasks.sort_by(|a, b| b.3.total_cmp(&a.3));
    tasks
}

/// Dollars with cents: "$3.12".
pub fn usd(amount: f64) -> String {
    format!("${:.2}", amount + 0.)
}

/// Dollars as a limit reads: "$5", "$2.50".
pub fn usd_short(amount: f64) -> String {
    format!("${}", crate::ai::budget::money(amount))
}

/// What the heads-up and the limit say once a day, and each task over its
/// limit once.
pub fn check(cx: &mut App) {
    let today_date = Local::now().date_naive();
    let spent = today(cx);
    let Some(spend) = cx.try_global::<Spend>() else { return };
    let (warned, reached) = (spend.warned == Some(today_date), spend.reached == Some(today_date));
    if let Some(limit) = daily_limit(cx) {
        let warn_at: i64 = store::get(ids::WARN, None);
        let warn = limit * (warn_at as f64 / 100.);
        if spent >= limit && !reached {
            cx.global_mut::<Spend>().reached = Some(today_date);
            cx.global_mut::<Spend>().warned = Some(today_date);
            let pauses = pauses(cx);
            let detail = if pauses { "Agents on paid models wait for you" } else { "Agents go on, as Settings says" };
            notify::post(
                Notice::new(Kind::Spending, "spend:limit", format!("Today's {} limit is reached", usd_short(limit)))
                    .detail(detail)
                    .note(format!("{} spent today. {}.", usd(spent), detail))
                    .open(page::open)
                    .action("Raise for today", |_, cx| raise_for_today(cx)),
                cx,
            );
        } else if spent >= warn && spent < limit && !warned && warn_at < 100 {
            cx.global_mut::<Spend>().warned = Some(today_date);
            notify::post(
                Notice::new(Kind::Spending, "spend:warn", format!("{} of today's {} used", usd(spent), usd_short(limit)))
                    .detail("Spending")
                    .note(format!(
                        "Agents keep going. They'll {} at {}.",
                        if pauses(cx) { "pause and ask you" } else { "tell you" },
                        usd_short(limit)
                    ))
                    .open(page::open)
                    .action("Raise for today", |_, cx| raise_for_today(cx)),
                cx,
            );
        }
    }
    check_tasks(cx);
}

/// Tasks over the per-task limit: told once each.
pub fn check_tasks(cx: &mut App) {
    let over: Vec<(String, f64, crate::tasks::TaskSummary)> = crate::tasks::tasks(cx)
        .into_iter()
        .filter_map(|task| {
            let limit = limit_of(&task.session, cx)?;
            over(Some(limit), task.cost.unwrap_or(0.)).then(|| (task.session.entity_id().to_string(), limit, task))
        })
        .collect();
    for (key, limit, task) in over {
        if decided(&task.session, cx).told {
            continue;
        }
        decide(&task.session, |decided| decided.told = true, cx);
        let session = task.session.clone();
        let open = move |window: &mut Window, cx: &mut App| crate::panes::agents_panel::open_task(session.clone(), window, cx);
        let mut notice = Notice::new(Kind::Spending, format!("spend:task:{key}"), format!("{} reached its {} limit", task.title, usd_short(limit)))
            .detail(if pauses(cx) { "Paused before its next step" } else { "It goes on, as Settings says" })
            .open(open.clone());
        if pauses(cx) {
            let session = task.session.clone();
            notice = notice.primary("Let it go on", move |_, cx| crate::tasks::budget::go_on(&session, cx)).action("Open", open);
        }
        notify::post(notice, cx);
    }
}

/// Whether `task` and its agents spent its limit.
pub fn task_over(task: &Entity<crate::agents::AgentSession>, cx: &App) -> bool {
    over(limit_of(task, cx), live_cost(task.read(cx)))
}

/// Whether `cost` reached `limit`.
fn over(limit: Option<f64>, cost: f64) -> bool {
    limit.is_some_and(|limit| cost >= limit)
}

/// Start (once): read what was spent, and what was decided about tasks.
pub fn init(cx: &mut App) {
    if cx.has_global::<Spend>() {
        return;
    }
    let kept = kept_path().map(|path| load_kept(&path)).unwrap_or_default();
    cx.set_global(Spend { kept, ..Spend::default() });
    refresh(cx);
}

#[cfg(test)]
mod tests {
    use std::prelude::rust_2024::test;

    use dove_agent::session::store::UsageRecord;

    use super::*;

    fn used(day: u32, task: &str, flow: Option<&str>, model: &str, cost: f64) -> Use {
        Use {
            at: Local.with_ymd_and_hms(2026, 3, day, 12, 0, 0).unwrap(),
            task: task.into(),
            title: task.into(),
            cwd: "/code/dove".into(),
            flow: flow.map(Into::into),
            provider: "anthropic".into(),
            model: model.into(),
            tokens: 1000,
            cost,
            free: false,
            unknown: false,
        }
    }

    fn record(provider: &str, model: &str, cost: f64) -> UsageRecord {
        UsageRecord {
            at_ms: 0,
            task: "t".into(),
            title: None,
            cwd: String::new(),
            flow: None,
            provider: provider.into(),
            model: model.into(),
            input: 1_000_000,
            output: 500_000,
            cache_read: 0,
            cache_write: 0,
            cost,
        }
    }

    #[test]
    fn a_price_you_set_counts_where_dove_has_none_and_local_is_free() {
        let mut prices = HashMap::new();
        prices.insert("my-vllm/qwen-72b".to_string(), Price { input: 0.9, output: 0.9, free: false });
        prices.insert("anthropic/opus".to_string(), Price { input: 1., output: 1., free: false });
        let (cost, free, unknown) = price(&record("my-vllm", "qwen-72b", 0.), &prices, false, false);
        assert!((cost - 1.35).abs() < 1e-9 && !free && !unknown);
        assert_eq!(price(&record("anthropic", "opus", 2.), &prices, false, false), (2., false, false), "Dove's price first");
        assert_eq!(price(&record("anthropic", "opus", 2.), &prices, true, false).0, 1.5, "yours first when asked");
        assert_eq!(price(&record("other", "x", 0.), &prices, false, false), (0., false, true), "no price: $0, said so");
        assert_eq!(price(&record("ollama", "qwen3", 0.), &prices, false, true), (0., true, false));
    }

    #[test]
    fn days_weeks_and_months_add_up() {
        let uses = [used(2, "a", None, "opus", 1.), used(9, "b", None, "opus", 2.), used(10, "b", None, "opus", 0.5), used(10, "c", None, "opus", 0.25)];
        let today = NaiveDate::from_ymd_opt(2026, 3, 10).unwrap();
        let days = days(&uses, today, 30);
        assert_eq!(days.len(), 30);
        assert_eq!(days.last().copied(), Some((today, 0.75)));
        // The window starts on Feb 9: look up March's 9th by its date.
        let ninth = NaiveDate::from_ymd_opt(2026, 3, 9).unwrap();
        assert_eq!(days.iter().find(|(day, _)| *day == ninth).map(|(_, cost)| *cost), Some(2.));
        // Tuesday the 10th: Monday and Tuesday.
        assert_eq!(this_week(&uses, today), (2.75, 2, 2));
        assert_eq!(months(&uses, today).0, 3.75);
        let weeks = weeks(&uses, today, 3);
        assert_eq!(weeks.last().map(|(monday, cost)| (monday.day(), *cost)), Some((9, 2.75)));
    }

    #[test]
    fn where_it_went_groups_by_model_flow_and_project() {
        let uses = [used(3, "a", None, "opus", 1.), used(4, "b", Some("Reverse a function"), "sonnet", 3.), used(5, "c", None, "opus", 1.5)];
        let today = NaiveDate::from_ymd_opt(2026, 3, 10).unwrap();
        let models = breakdown(&uses, today, By::Models);
        assert_eq!(models.iter().map(|line| (line.name.as_str(), line.cost)).collect::<Vec<_>>(), [("sonnet", 3.), ("opus", 2.5)]);
        let flows = breakdown(&uses, today, By::Flows);
        assert_eq!(flows[1].name, DEFAULT_TEAM);
        assert_eq!(flows[1].tasks, 2);
        assert_eq!(breakdown(&uses, today, By::Projects)[0].name, "dove");
        assert_eq!(project_name("/code/dove/.dove/worktrees/task-1"), "dove");
    }

    #[test]
    fn todays_tasks_list_the_costliest_first() {
        let uses = [used(10, "a", None, "opus", 0.5), used(10, "b", Some("f"), "opus", 1.1), used(10, "a", None, "opus", 0.3), used(9, "c", None, "opus", 9.)];
        let today = NaiveDate::from_ymd_opt(2026, 3, 10).unwrap();
        let tasks = tasks_today(&uses, today);
        assert_eq!(tasks.iter().map(|(task, _, flow, _)| (task.as_str(), *flow)).collect::<Vec<_>>(), [("b", true), ("a", false)]);
        assert!((tasks[1].3 - 0.8).abs() < 1e-9);
    }

    /// Today's models without a price are named once each, whatever their
    /// answers; other days' and priced ones don't count.
    #[test]
    fn models_without_a_price_today_are_counted_once() {
        let unknown = |day, model: &str| Use { unknown: true, ..used(day, "a", None, model, 0.) };
        let uses = [unknown(10, "flash"), unknown(10, "flash"), unknown(10, "lite"), unknown(9, "old"), used(10, "b", None, "opus", 1.)];
        let today = NaiveDate::from_ymd_opt(2026, 3, 10).unwrap();
        assert_eq!(unpriced(&uses, today), 2);
        assert_eq!(unpriced(&uses[3..], today), 0);
        assert_eq!(not_priced(1), "1 model not priced");
        assert_eq!(not_priced(2), "2 models not priced");
    }

    /// The per-task limit counts the task's workers, not only its lead.
    #[test]
    fn a_task_limit_counts_every_agent_of_the_task() {
        let cost = cost_of(Some(0.8), [Some(15.), None]);
        assert!(cost.is_some_and(|cost| (cost - 15.8).abs() < 1e-9));
        assert!(over(Some(3.), cost.unwrap_or(0.)), "the workers' $15 count");
        assert_eq!(cost_of(None, [Some(2.)]), Some(2.), "a lead that said nothing yet");
        assert_eq!(cost_of(None, [None]), None);
        assert!(!over(None, 99.), "no limit");
    }

    /// Only what a task spent since the last read counts beyond it: not
    /// its earlier cost after Clear history (the read has none of it).
    #[test]
    fn a_task_counts_only_what_it_spent_since_the_read() {
        assert_eq!(since_read(6.5, Some(6.)), 0.5);
        assert_eq!(since_read(0.4, None), 0.4, "started after the read");
        assert_eq!(since_read(1., Some(2.)), 0.);
    }

    /// A limit given to a task, "Let it go on" and the notice are kept
    /// across restarts.
    #[test]
    fn what_was_decided_about_a_task_is_kept() {
        let dir = std::env::temp_dir().join(format!("dove-spend-kept-{}", std::process::id()));
        let path = dir.join("dove").join(KEPT);
        assert!(load_kept(&path).is_empty());
        let decided = TaskLimit { limit: Some(3.), let_go: true, told: true };
        save_kept(&path, &HashMap::from([("session-1".to_string(), decided)]));
        assert_eq!(load_kept(&path).get("session-1"), Some(&decided));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
