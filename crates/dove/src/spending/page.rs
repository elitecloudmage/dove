//! Settings › Spending's own pieces (frame 155504): today, this week and
//! this month; the last 30 days (or 12 weeks) as bars against the daily
//! limit; where this month went by model, flow or project; the limits'
//! dollar steppers; your prices for models Dove doesn't know (sheet 156515
//! "A model without a known price"); the privacy note; Export as CSV and
//! Clear history.

use chrono::{Datelike as _, Local, NaiveDate};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    Icon,
    input::{Input, InputState},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use serde_json::json;

use super::{By, Line, Price, ids};
use crate::{
    kit::{Btn, Control as _},
    pages::settings::kit,
    settings::store::{self, RowCx, Scope},
    theme::{Tokens, tokens, with_alpha},
};

/// Open Settings › Spending.
pub fn open(window: &mut Window, cx: &mut App) {
    let Some(workspace) = cx.try_global::<crate::panes::PaneDeps>().and_then(|deps| deps.workspace.upgrade()) else { return };
    window.defer(cx, move |window, cx| {
        workspace.update(cx, |workspace, cx| workspace.open_settings_page(crate::settings::registry::Page::Spending, window, cx));
    });
}

/// Open Spending with "Set prices" open, where a model without a price gets
/// one.
pub fn open_prices(window: &mut Window, cx: &mut App) {
    ui(cx).pricing = true;
    cx.refresh_windows();
    open(window, cx);
}

/// "Set a price": opens the prices under Custom models.
fn set_a_price(id: &'static str, t: &Tokens) -> Stateful<Div> {
    div()
        .id(id)
        .control(accesskit::Role::Link, "Set a price", t)
        .flex_none()
        .text_size(px(11.5))
        .line_height(px(14.))
        .text_color(t.blue)
        .cursor_pointer()
        .hover(|this| this.underline())
        .on_click(|_, window, cx| open_prices(window, cx))
        .child("Set a price")
}

/// Under today's total and beside the daily limit, while models answered
/// today without a price: "1 model not priced isn't counted · Set a price".
fn unpriced_note(id: &'static str, cx: &App, t: &Tokens) -> Option<Div> {
    let count = super::unpriced_today(cx);
    (count > 0).then(|| {
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .child(kit_tag(format!("{} isn't counted", super::not_priced(count)), t))
            .child(set_a_price(id, t))
    })
}

/// What the page keeps between frames.
#[derive(Default)]
struct Ui {
    weeks: bool,
    by: Option<By>,
    /// "Set prices" is open.
    pricing: bool,
}

impl Global for Ui {}

fn ui(cx: &mut App) -> &mut Ui {
    cx.default_global::<Ui>()
}

/// The page reads what was spent once it shows.
fn ensure_read(cx: &mut App) {
    if !cx.try_global::<super::Spend>().is_some_and(|spend| spend.read) {
        super::init(cx);
    }
}

/// A small segmented control (Days | Weeks, Models | Flows | Projects).
fn segment(id: &'static str, labels: &[&'static str], selected: usize, t: &Tokens, pick: impl Fn(usize, &mut App) + Clone + 'static) -> Div {
    div().flex().flex_none().items_center().gap(px(2.)).p(px(2.)).rounded(px(7.)).bg(t.veil(0x0f)).children(labels.iter().enumerate().map(|(ix, label)| {
        let on = ix == selected;
        let pick = pick.clone();
        div()
            .id((id, ix))
            .control(accesskit::Role::Tab, *label, t)
            .aria_selected(on)
            .py(px(3.))
            .px(px(10.))
            .rounded(px(5.))
            .text_size(px(12.))
            .line_height(px(15.))
            .when(on, |this| this.bg(t.veil(0x24)).font_weight(FontWeight::MEDIUM).text_color(t.text))
            .when(!on, |this| this.text_color(t.text_secondary).cursor_pointer().hover(|this| this.bg(t.veil(0x0a))))
            .on_click(move |_, _, cx| {
                pick(ix, cx);
                cx.refresh_windows();
            })
            .child(*label)
    }))
}

fn stat_card(label: impl Into<SharedString>, amount: f64, below: impl IntoElement, t: &Tokens) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .gap(px(4.))
        .py(px(12.))
        .px(px(14.))
        .rounded(px(10.))
        .border_1()
        .border_color(t.veil(0x0f))
        .bg(t.card_bg)
        .child(div().text_size(px(11.5)).line_height(px(14.)).text_color(t.text_muted).child(label.into()))
        .child(div().text_size(px(20.)).line_height(px(24.)).font_weight(FontWeight::SEMIBOLD).text_color(t.text).child(super::usd(amount)))
        .child(below)
}

/// Today, this week, this month.
pub fn summary(_: &RowCx, _: &mut Window, cx: &mut App) -> AnyElement {
    ensure_read(cx);
    let t = tokens(cx);
    let now = Local::now();
    let today = now.date_naive();
    let uses = super::uses(cx);
    let spent = super::total(uses, today, today);
    let (week, days, tasks) = super::this_week(uses, today);
    let (month, last_month) = super::months(uses, today);
    let limit = super::daily_limit(cx);
    let warn = f64::from(store::get::<i32>(ids::WARN, None)) / 100.;
    let share = limit.map_or(0., |limit| (spent / limit).min(1.));
    let fill = if share >= 1. { t.red } else if share >= warn { t.yellow } else { t.blue };
    let previous = today.with_day(1).and_then(|first| first.pred_opt()).unwrap_or(today);
    let small = |text: String| div().text_size(px(11.5)).line_height(px(14.)).text_color(t.text_muted).child(text);
    div()
        .flex()
        .items_center()
        .gap(px(12.))
        .w_full()
        .child(
            stat_card(
                "Today",
                spent,
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .w_full()
                    .when(limit.is_some(), |this| {
                        this.child(
                            div()
                                .w_full()
                                .h(px(4.))
                                .rounded(px(2.))
                                .bg(t.veil(0x1a))
                                .overflow_hidden()
                                .child(div().h_full().w(relative(share as f32)).rounded(px(2.)).bg(fill)),
                        )
                    })
                    .child(small(match limit {
                        Some(limit) => format!("of your {} limit", super::usd_short(limit)),
                        None => "No daily limit".into(),
                    }))
                    .children(unpriced_note("spend-today-unpriced", cx, &t)),
                &t,
            ),
        )
        .child(stat_card(
            "This week",
            week,
            small(format!("{days} day{} · {tasks} task{}", if days == 1 { "" } else { "s" }, if tasks == 1 { "" } else { "s" })),
            &t,
        ))
        .child(stat_card(
            format!("{} so far", now.format("%B")),
            month,
            small(format!("{} was {}", previous.format("%B"), super::usd(last_month))),
            &t,
        ))
        .into_any_element()
}

/// The chart's drawing height: bars stand on its bottom, the limit line
/// sits 100px above it.
const CHART_HEIGHT: f32 = 120.;
const LIMIT_AT: f32 = 100.;

/// Last 30 days (or 12 weeks), against the daily limit.
pub fn chart(_: &RowCx, _: &mut Window, cx: &mut App) -> AnyElement {
    ensure_read(cx);
    let t = tokens(cx);
    let weeks = ui(cx).weeks;
    let today = Local::now().date_naive();
    let uses = super::uses(cx);
    let limit = super::daily_setting();
    let bars: Vec<(NaiveDate, f64)> = if weeks { super::weeks(uses, today, 12) } else { super::days(uses, today, 30) };
    // A week's limit is seven days'.
    let bar_limit = limit.map(|limit| if weeks { limit * 7. } else { limit });
    let highest = bars.iter().map(|(_, cost)| *cost).fold(0., f64::max);
    let scale = match bar_limit {
        Some(limit) => f64::from(LIMIT_AT) / limit,
        None => f64::from(LIMIT_AT) / highest.max(f64::EPSILON),
    };
    let count = bars.len();
    let last = count.saturating_sub(1);
    let columns = bars.iter().enumerate().map(|(ix, (_, cost))| {
        let height = ((cost * scale) as f32).clamp(if *cost > 0. { 4. } else { 0. }, CHART_HEIGHT);
        let hit = bar_limit.is_some_and(|limit| *cost >= limit);
        let colour = if ix == last { t.blue } else if hit { t.yellow } else { t.veil(0x38) };
        div().flex().flex_1().h_full().items_end().justify_center().child(div().w(px(14.)).h(px(height)).rounded(px(3.)).bg(colour))
    });
    let label = |date: NaiveDate| date.format("%b %-d").to_string();
    let first = bars.first().map(|(date, _)| label(*date)).unwrap_or_default();
    let middle = bars.get(count / 2).map(|(date, _)| label(*date)).unwrap_or_default();
    let limit_line = bar_limit.map(|limit| {
        let words = if weeks { format!("{} a week", super::usd_short(limit)) } else { format!("{} daily limit", super::usd_short(limit)) };
        div()
            .absolute()
            .left_0()
            .right_0()
            .top(px(CHART_HEIGHT - LIMIT_AT))
            .child(
                div()
                    .flex()
                    .w_full()
                    .h(px(1.))
                    .overflow_hidden()
                    .gap(px(3.))
                    .children((0..104).map(|_| div().flex_none().w(px(3.)).h_full().bg(with_alpha(t.yellow, 0xb3)))),
            )
            .child(div().absolute().right(px(28.)).bottom(px(4.)).text_size(px(10.5)).line_height(px(13.)).text_color(t.yellow).child(words))
    });
    let picked = usize::from(weeks);
    div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .w_full()
        .pt(px(14.))
        .pb(px(12.))
        .px(px(20.))
        .rounded(px(10.))
        .border_1()
        .border_color(t.veil(0x0f))
        .bg(t.card_bg)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(div().text_size(px(12.5)).font_weight(FontWeight::SEMIBOLD).text_color(t.text).child(if weeks { "Last 12 weeks" } else { "Last 30 days" }))
                .child(div().flex_1())
                .when(bar_limit.is_some(), |this| {
                    this.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .child(div().size(px(7.)).rounded_full().bg(t.yellow))
                            .child(div().text_size(px(11.)).text_color(t.text_muted).child("hit the limit")),
                    )
                })
                .child(segment("spend-chart-by", &["Days", "Weeks"], picked, &t, |ix, cx| ui(cx).weeks = ix == 1)),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(div().relative().flex().w_full().h(px(CHART_HEIGHT)).children(columns).children(limit_line))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .text_size(px(10.5))
                        .line_height(px(13.))
                        .text_color(t.text_muted)
                        .child(div().flex_1().child(first))
                        .child(div().flex_1().flex().justify_center().child(middle))
                        .child(div().flex_1().flex().justify_end().text_color(t.blue).child(if weeks { "this week" } else { "today" })),
                ),
        )
        .into_any_element()
}

/// A model's name as the pickers write it ("Opus 5.5"), else its id
/// without a gateway's vendor ("deepseek/deepseek-v4": "deepseek-v4").
fn model_name(provider: &str, model: &str, cx: &App) -> String {
    let id = format!("{provider}/{model}");
    crate::tasks::model_choices(cx)
        .iter()
        .find(|choice| *choice.id == *id)
        .map_or_else(|| model.rsplit('/').next().unwrap_or(model).to_string(), |choice| choice.name.to_string())
}

/// "2.1M tokens".
pub fn tokens_text(tokens: u64) -> String {
    match tokens {
        0..1_000 => format!("{tokens} tokens"),
        1_000..1_000_000 => format!("{:.0}K tokens", tokens as f64 / 1e3),
        _ => format!("{:.1}M tokens", tokens as f64 / 1e6),
    }
}

/// Where this month went.
pub fn breakdown(_: &RowCx, _: &mut Window, cx: &mut App) -> AnyElement {
    ensure_read(cx);
    let t = tokens(cx);
    let by = ui(cx).by.unwrap_or(By::Models);
    let lines = super::breakdown(super::uses(cx), Local::now().date_naive(), by);
    let highest = lines.iter().map(|line| line.cost).fold(0., f64::max).max(f64::EPSILON);
    let hues = [t.purple, t.blue, t.teal, t.orange, t.pink, t.indigo];
    let names = crate::ai::ui::provider_names();
    let rows: Vec<AnyElement> = if lines.is_empty() {
        vec![div().px(px(14.)).py(px(11.)).text_size(px(12.5)).text_color(t.text_muted).child("Nothing spent this month yet.").into_any_element()]
    } else {
        lines.iter().enumerate().map(|(ix, line)| line_row(line, ix, by, highest, hues[ix % hues.len()], &names, &t, cx)).collect()
    };
    let picked = match by {
        By::Models => 0,
        By::Flows => 1,
        By::Projects => 2,
    };
    div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .w_full()
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(4.))
                .child(div().text_size(px(12.5)).font_weight(FontWeight::SEMIBOLD).text_color(t.text_secondary).child("Where it went this month"))
                .child(div().flex_1())
                .child(segment("spend-by", &["Models", "Flows", "Projects"], picked, &t, |ix, cx| {
                    ui(cx).by = Some([By::Models, By::Flows, By::Projects][ix]);
                })),
        )
        .child(kit::card(rows, &t))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)] // one row's parts, all needed to draw it
fn line_row(line: &Line, ix: usize, by: By, highest: f64, hue: Hsla, names: &[(String, String)], t: &Tokens, cx: &App) -> AnyElement {
    let (icon, name, provider_name): (AnyElement, String, Option<String>) = match by {
        By::Models => {
            let provider = line.provider.clone().unwrap_or_default();
            let shown = crate::ai::ui::is_gateway(&provider) || crate::ai::is_local_provider(&provider);
            (
                crate::ai::ui::brand(&provider, t),
                model_name(&provider, &line.name, cx),
                shown.then(|| crate::ai::ui::name_of(names, &provider)),
            )
        }
        By::Flows if line.name == super::DEFAULT_TEAM => {
            (Icon::new(IconName::Bot).size(px(14.)).text_color(t.blue).into_any_element(), line.name.clone(), None)
        }
        By::Flows => (Icon::new(IconName::GitFork).size(px(14.)).text_color(t.orange).into_any_element(), line.name.clone(), None),
        By::Projects => (Icon::new(IconName::Folder).size(px(14.)).text_color(t.text_secondary).into_any_element(), line.name.clone(), None),
    };
    let fill = if line.free { t.green } else { hue };
    let share = if line.free { 0.02 } else { (line.cost / highest).clamp(0.02, 1.) as f32 };
    let unit = match by {
        By::Flows if line.name != super::DEFAULT_TEAM => "run",
        _ => "task",
    };
    let count = format!("{} {unit}{}", line.tasks, if line.tasks == 1 { "" } else { "s" });
    let each = (line.tasks > 0 && !line.free).then(|| format!("{} each", super::usd(line.cost / line.tasks as f64)));
    div()
        .id(("spend-line", ix))
        .flex()
        .items_center()
        .gap(px(10.))
        .h(px(36.))
        .px(px(14.))
        .child(div().flex().flex_none().w(px(16.)).justify_center().child(icon))
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(6.))
                .w(px(200.))
                .overflow_hidden()
                .child(div().truncate().text_size(px(12.5)).text_color(t.text).child(name))
                .when_some(provider_name, |this, provider| this.child(div().flex_none().text_size(px(11.)).text_color(t.text_muted).child(provider)))
                // The model's price is what's unknown: said on its own row.
                .when(line.unknown && by == By::Models, |this| this.child(kit_tag("price unknown", t))),
        )
        .map(|this| match by {
            By::Models => this.child(div().flex_none().w(px(90.)).text_size(px(11.5)).text_color(t.text_muted).child(tokens_text(line.tokens))),
            _ => this
                .child(div().flex_none().w(px(70.)).text_size(px(11.5)).text_color(t.text_muted).child(count))
                .child(div().flex_none().w(px(80.)).text_size(px(11.5)).text_color(t.text_muted).children(each)),
        })
        .child(
            div()
                .flex_none()
                .w(px(if by == By::Models { 160. } else { 72. }))
                .h(px(6.))
                .rounded(px(3.))
                .bg(t.veil(0x12))
                .child(div().h_full().w(relative(share)).rounded(px(3.)).bg(fill)),
        )
        .child(div().flex_1())
        .child(if line.free {
            div().text_size(px(12.5)).text_color(t.green).child("free")
        } else {
            div().text_size(px(12.5)).text_color(t.text).child(super::usd(line.cost))
        })
        .into_any_element()
}

/// A yellow "⚠ price unknown" tag.
fn kit_tag(text: impl Into<SharedString>, t: &Tokens) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(3.))
        .px(px(5.))
        .rounded(px(4.))
        .bg(with_alpha(t.yellow, 0x29))
        .child(Icon::new(IconName::TriangleAlert).size(px(10.)).text_color(t.yellow))
        .child(div().text_size(px(10.5)).line_height(px(14.)).text_color(t.yellow).child(text.into()))
}

// ----- The limits' steppers -----

/// The next amount up or down from `value`: dollars by one up to $10,
/// then by five; 0 is no limit.
pub fn step(value: f64, up: bool) -> f64 {
    let value = (value.max(0.) * 100.).round() / 100.;
    if up {
        if value < 10. { value.floor() + 1. } else { (value / 5.).floor() * 5. + 5. }
    } else if value <= 10. {
        (value.ceil() - 1.).max(0.)
    } else {
        (value / 5.).ceil() * 5. - 5.
    }
}

fn money_stepper(row: &RowCx, unit: &'static str, cx: &mut App) -> AnyElement {
    let t = tokens(cx);
    let id = row.setting.id;
    let value = row.value.as_f64().unwrap_or(0.);
    let scope = row.scope.clone();
    let bump = move |up: bool| {
        let scope = scope.clone();
        move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
            let next = step(value, up);
            store::set(id, &scope, (next > 0.).then(|| json!(next)), cx);
            super::refresh(cx);
        }
    };
    let button = |name: &'static str, icon: IconName, size: f32| {
        div()
            .id(name)
            .flex()
            .items_center()
            .justify_center()
            .size(px(26.))
            .cursor_pointer()
            .hover(|this| this.bg(t.veil(0x0a)))
            .child(Icon::new(icon).size(px(size)).text_color(t.text_secondary))
    };
    div()
        .id(SharedString::from(format!("money-{id}")))
        .flex()
        .flex_none()
        .items_center()
        .h(px(28.))
        .rounded(px(6.))
        .bg(t.veil(0x0a))
        .border_1()
        .border_color(t.veil(0x1a))
        .child(button("minus", IconName::Minus, 16.).control(accesskit::Role::Button, format!("Lower the {}", limit_name(unit)), &t).on_click(bump(false)))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(4.))
                .h(px(26.))
                .px(px(8.))
                .border_l_1()
                .border_r_1()
                .border_color(t.veil(0x14))
                .map(|this| {
                    if value > 0. {
                        this.child(div().text_size(px(12.5)).text_color(t.text).child(super::usd_short(value)))
                            .child(div().text_size(px(11.5)).line_height(px(14.)).text_color(t.text_muted).child(unit))
                    } else {
                        this.child(div().text_size(px(12.5)).text_color(t.text_muted).child("No limit"))
                    }
                }),
        )
        .child(button("plus", IconName::Plus, 15.).control(accesskit::Role::Button, format!("Raise the {}", limit_name(unit)), &t).on_click(bump(true)))
        .into_any_element()
}

/// How a screen reader names the limit a stepper sets ("a day": the daily limit).
fn limit_name(unit: &str) -> &'static str {
    if unit == "a day" { "daily limit" } else { "limit per task" }
}

/// The daily limit's stepper, beside what it can't count: today's answers
/// from models without a price.
pub fn daily_stepper(row: &RowCx, _: &mut Window, cx: &mut App) -> AnyElement {
    let t = tokens(cx);
    let note = super::daily_setting().and_then(|_| unpriced_note("spend-limit-unpriced", cx, &t));
    let stepper = money_stepper(row, "a day", cx);
    match note {
        Some(note) => div().flex().items_center().gap(px(10.)).child(note).child(stepper).into_any_element(),
        None => stepper,
    }
}

pub fn task_stepper(row: &RowCx, _: &mut Window, cx: &mut App) -> AnyElement {
    money_stepper(row, "a task", cx)
}

// ----- Prices -----

/// "Set prices", and under the card while open, a price for each model
/// Dove doesn't know (and those you priced).
pub fn set_prices_button(_: &RowCx, _: &mut Window, cx: &mut App) -> AnyElement {
    let open = cx.try_global::<Ui>().is_some_and(|ui| ui.pricing);
    Btn::new("spend-set-prices", if open { "Done" } else { "Set prices" })
        .on_click(|_, _, cx| {
            let ui = ui(cx);
            ui.pricing = !ui.pricing;
            cx.refresh_windows();
        })
        .into_any_element()
}

/// The models to price: those with answers and no price, and yours.
fn to_price(cx: &App) -> Vec<(String, String)> {
    let mut models: Vec<(String, String)> = Vec::new();
    for used in super::uses(cx).iter().filter(|used| used.unknown) {
        if !models.iter().any(|(provider, model)| *provider == used.provider && *model == used.model) {
            models.push((used.provider.clone(), used.model.clone()));
        }
    }
    for key in super::prices(cx).keys() {
        if let Some((provider, model)) = key.split_once('/')
            && !models.iter().any(|(p, m)| p == provider && m == model)
        {
            models.push((provider.to_string(), model.to_string()));
        }
    }
    models
}

/// Whether "Set prices" is open.
pub fn pricing(cx: &App) -> bool {
    cx.try_global::<Ui>().is_some_and(|ui| ui.pricing)
}

/// The prices editor: one card per model.
pub fn prices_block(_: &RowCx, window: &mut Window, cx: &mut App) -> AnyElement {
    let t = tokens(cx);
    let models = to_price(cx);
    if models.is_empty() {
        return kit::note("Every model you used has a price. A model without one shows here.", &t).into_any_element();
    }
    let prices = super::prices(cx);
    let cards: Vec<AnyElement> = models
        .into_iter()
        .map(|(provider, model)| {
            let key = format!("{provider}/{model}");
            let price = prices.get(&key).copied();
            price_card(&provider, &model, price, window, cx, &t)
        })
        .collect();
    div().flex().flex_col().gap(px(8.)).w_full().children(cards).into_any_element()
}

fn price_card(provider: &str, model: &str, price: Option<Price>, window: &mut Window, cx: &mut App, t: &Tokens) -> AnyElement {
    let key = format!("{provider}/{model}");
    let field = |which: &'static str, value: Option<f64>, window: &mut Window, cx: &mut App| {
        window.use_keyed_state(SharedString::from(format!("price-{which}-{key}")), cx, move |window, cx| {
            let mut state = InputState::new(window, cx).placeholder("$0.00");
            if let Some(value) = value {
                state.set_value(format!("${value:.2}"), window, cx);
            }
            state
        })
    };
    let input = field("in", price.map(|price| price.input), window, cx);
    let output = field("out", price.map(|price| price.output), window, cx);
    let free = window.use_keyed_state(SharedString::from(format!("price-free-{key}")), cx, move |_, _| price.is_some_and(|price| price.free));
    let is_free = *free.read(cx);
    let error = window.use_keyed_state(SharedString::from(format!("price-error-{key}")), cx, |_, _| None::<SharedString>);
    let shown_error = error.read(cx).clone();
    let labelled = |label: &'static str, state: &Entity<InputState>| {
        div()
            .flex()
            .flex_col()
            .flex_1()
            .gap(px(4.))
            .child(div().text_size(px(11.)).text_color(t.text_muted).child(label))
            .child(
                div()
                    .flex()
                    .items_center()
                    .h(px(28.))
                    .px(px(8.))
                    .rounded(px(6.))
                    .bg(t.input_bg)
                    .border_1()
                    .border_color(t.veil(0x1a))
                    .when(is_free, |this| this.opacity(0.4))
                    .child(Input::new(state).appearance(false).px_0().py_0().text_size(px(12.5))),
            )
    };
    let save_key = key.clone();
    let (save_in, save_out, save_free, save_error) = (input.clone(), output.clone(), free.clone(), error.clone());
    div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .p(px(12.))
        .rounded(px(10.))
        .border_1()
        .border_color(t.veil(0x0f))
        .bg(t.card_bg)
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(Icon::new(IconName::Braces).size(px(12.)).text_color(t.text_secondary))
                .child(div().text_size(px(12.)).text_color(t.text).child(format!("{provider} / {model}")))
                .when(price.is_none(), |this| this.child(kit_tag("price unknown", t)))
                .child(div().flex_1())
                .child(div().text_size(px(11.)).text_color(t.text_muted).child(match price {
                    None => "counted as $0".to_string(),
                    Some(price) if price.free => "free".to_string(),
                    Some(price) => format!("${:.2} / ${:.2} per 1M", price.input, price.output),
                })),
        )
        .child(div().text_size(px(12.5)).font_weight(FontWeight::SEMIBOLD).text_color(t.text).child(format!("Set a price for {model}")))
        .child(div().flex().gap(px(8.)).child(labelled("Input, per 1M tokens", &input)).child(labelled("Output, per 1M tokens", &output)))
        .when_some(shown_error, |this, error| this.child(div().text_size(px(11.5)).text_color(t.red).child(error)))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .id(SharedString::from(format!("price-free-box-{key}")))
                        .control(accesskit::Role::CheckBox, "It's free: it runs on my own machine", t)
                        .aria_toggled(if is_free { accesskit::Toggled::True } else { accesskit::Toggled::False })
                        .flex()
                        .items_center()
                        .gap(px(7.))
                        .cursor_pointer()
                        .on_click(move |_, _, cx| free.update(cx, |free, cx| {
                            *free = !*free;
                            cx.notify();
                        }))
                        .child(kit::checkbox(is_free, t))
                        .child(div().text_size(px(11.5)).text_color(t.text_secondary).child("It's free: it runs on my own machine")),
                )
                .child(div().flex_1())
                .when(price.is_some(), |this| {
                    let key = key.clone();
                    this.child(Btn::new(SharedString::from(format!("price-clear-{key}")), "Remove").on_click(move |_, _, cx| super::set_price(&key, None, cx)))
                })
                .child(Btn::new(SharedString::from(format!("price-save-{save_key}")), "Save").primary().on_click(move |_, _, cx| {
                    let free = *save_free.read(cx);
                    let parsed = if free {
                        Ok(Price { input: 0., output: 0., free: true })
                    } else {
                        parse_price(save_in.read(cx).value().as_ref()).and_then(|input| {
                            parse_price(save_out.read(cx).value().as_ref()).map(|output| Price { input, output, free: false })
                        })
                    };
                    match parsed {
                        Ok(price) => {
                            save_error.update(cx, |error, _| *error = None);
                            super::set_price(&save_key, Some(price), cx);
                        }
                        Err(message) => save_error.update(cx, |error, cx| {
                            *error = Some(message.into());
                            cx.notify();
                        }),
                    }
                })),
        )
        .into_any_element()
}

/// "$0.90", "0.9" → 0.9 dollars per million tokens.
pub fn parse_price(text: &str) -> Result<f64, String> {
    let cleaned = text.trim().trim_start_matches('$').trim();
    match cleaned.parse::<f64>() {
        Ok(value) if value.is_finite() && value >= 0. => Ok(value),
        _ => Err("Type a price in dollars per million tokens, like $0.90.".into()),
    }
}

// ----- The right column's foot -----

/// "Dove has no account, so nobody else sees this…"
pub fn privacy(_: &RowCx, _: &mut Window, cx: &mut App) -> AnyElement {
    let t = tokens(cx);
    div()
        .flex()
        .w_full()
        .gap(px(9.))
        .py(px(10.))
        .px(px(12.))
        .rounded(px(9.))
        .bg(t.veil(0x08))
        .border_1()
        .border_color(t.veil(0x12))
        .child(Icon::new(IconName::Lock).size(px(15.)).text_color(t.text_muted))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(12.))
                .line_height(px(17.))
                .text_color(t.text_muted)
                .child("Dove has no account, so nobody else sees this. Your provider's bill is the final word; this is an estimate from their prices."),
        )
        .into_any_element()
}

/// Export as CSV and Clear history.
pub fn actions(_: &RowCx, _: &mut Window, cx: &mut App) -> AnyElement {
    let t = tokens(cx);
    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .w_full()
        .child(Btn::new("spend-export", "Export as CSV").icon(IconName::ArrowDown).on_click(|_, _, cx| export(cx)))
        .child(div().flex_1())
        .child(
            div()
                .id("spend-clear")
                .control(accesskit::Role::Button, "Clear history", &t)
                .text_size(px(12.))
                .text_color(t.text_muted)
                .cursor_pointer()
                .hover(|this| this.text_color(t.text))
                .on_click(|_, _, cx| {
                    // Answers before now aren't counted any more; nothing
                    // is deleted from the tasks themselves.
                    store::set(ids::SINCE, &Scope::User, Some(json!(Local::now().timestamp_millis())), cx);
                    super::refresh(cx);
                })
                .child("Clear history"),
        )
        .into_any_element()
}

/// Every answer read, as CSV.
pub fn csv(uses: &[super::Use]) -> String {
    let quote = |text: &str| format!("\"{}\"", text.replace('"', "\"\""));
    let mut out = String::from("time,task,project,flow,provider,model,tokens,cost_usd\n");
    for used in uses {
        out.push_str(&format!(
            "{},{},{},{},{},{},{},{:.4}\n",
            used.at.format("%Y-%m-%d %H:%M:%S"),
            quote(&used.title),
            quote(&super::project_name(&used.cwd)),
            quote(used.flow.as_deref().unwrap_or("")),
            quote(&used.provider),
            quote(&used.model),
            used.tokens,
            used.cost
        ));
    }
    out
}

fn export(cx: &mut App) {
    let text = csv(super::uses(cx));
    let home = dove_os::paths::home_dir().unwrap_or_default();
    let picked = cx.prompt_for_new_path(&home, Some("dove-spending.csv"));
    cx.spawn(async move |_| {
        let Ok(Ok(Some(path))) = picked.await else { return };
        if let Err(error) = std::fs::write(&path, text) {
            log::warn!("exporting spending to {}: {error}", path.display());
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use std::prelude::rust_2024::test;

    use super::*;

    #[test]
    fn limits_step_by_a_dollar_then_by_five() {
        assert_eq!(step(0., true), 1.);
        assert_eq!(step(5., true), 6.);
        assert_eq!(step(10., true), 15.);
        assert_eq!(step(15., false), 10.);
        assert_eq!(step(10., false), 9.);
        assert_eq!(step(1., false), 0., "down to no limit");
        assert_eq!(step(2.5, true), 3.);
        assert_eq!(step(12., false), 10.);
    }

    #[test]
    fn prices_read_in_dollars_and_tokens_read_short() {
        assert_eq!(parse_price("$0.90"), Ok(0.9));
        assert_eq!(parse_price(" 3 "), Ok(3.));
        assert!(parse_price("cheap").is_err() && parse_price("-1").is_err());
        assert_eq!(tokens_text(2_100_000), "2.1M tokens");
        assert_eq!(tokens_text(48_000), "48K tokens");
    }

    #[test]
    fn the_csv_quotes_what_needs_it() {
        let used = super::super::Use {
            at: Local::now(),
            task: "t".into(),
            title: "fix \"the\" gutter".into(),
            cwd: "/code/dove".into(),
            flow: None,
            provider: "anthropic".into(),
            model: "opus".into(),
            tokens: 10,
            cost: 0.5,
            free: false,
            unknown: false,
        };
        let csv = csv(&[used]);
        assert!(csv.lines().nth(1).unwrap().contains(",\"fix \"\"the\"\" gutter\",\"dove\",\"\",\"anthropic\",\"opus\",10,0.5000"));
    }
}
