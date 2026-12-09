//! Where cost shows outside Settings (sheet 156515): the status bar's
//! "$3.12 today" and its popover (the costliest tasks today, Spending
//! settings), and a task's cost on its Plan card, which opens what it cost
//! by agent and model against the per-task limit.

use chrono::Local;
use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::{
    agents::AgentSession,
    kit::{Control as _, Role, role_icon},
    shell::popups::ShellPopups,
    theme::{Tokens, tokens},
};

/// The status bar's item: "$3.12 today", once anything was spent today;
/// "$0.00 today · 1 model not priced" while models answered without a price
/// (counted as $0, so the daily limit can't see them).
pub fn status_text(cx: &App) -> Option<SharedString> {
    let spent = super::today(cx);
    let unpriced = super::unpriced_today(cx);
    let text = format!("{} today", super::usd(spent));
    match unpriced {
        0 => (spent > 0.).then(|| text.into()),
        count => Some(format!("{text} · {}", super::not_priced(count)).into()),
    }
}

/// The popover's width.
pub const WIDTH: f32 = 340.;

/// How many tasks "Most today" names before "N more tasks".
const NAMED: usize = 3;

/// The status bar's popover: today against the daily limit, the tasks
/// that cost the most, and the way to Spending.
pub fn render_today(popups: WeakEntity<ShellPopups>, cx: &mut App) -> AnyElement {
    let t = tokens(cx);
    let today = Local::now().date_naive();
    let uses = super::uses(cx);
    let spent = super::total(uses, today, today);
    let tasks = super::tasks_today(uses, today);
    let unpriced = super::unpriced(uses, today);
    let limit = super::daily_limit(cx);
    let share = limit.map_or(0., |limit| (spent / limit).min(1.)) as f32;
    let warn = f64::from(crate::settings::store::get::<i32>(super::ids::WARN, None)) / 100.;
    let fill = if f64::from(share) >= 1. { t.red } else if f64::from(share) >= warn { t.yellow } else { t.blue };
    let line = |id: (&'static str, usize), icon: Option<(IconName, Hsla)>, name: String, cost: f64, muted: bool| {
        div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(8.))
            .py(px(5.))
            .children(icon.map(|(icon, hue)| Icon::new(icon).size(px(15.)).text_color(hue)))
            .child(div().flex_1().min_w_0().truncate().text_size(px(12.5)).text_color(if muted { t.text_muted } else { t.text }).child(name))
            .child(div().flex_none().text_size(px(12.5)).text_color(if muted { t.text_muted } else { t.text }).child(super::usd(cost)))
    };
    let mut rows: Vec<AnyElement> = tasks
        .iter()
        .take(NAMED)
        .enumerate()
        .map(|(ix, (_, title, flow, cost))| {
            let icon = if *flow { (IconName::GitFork, t.orange) } else { (IconName::ListChecks, t.text_secondary) };
            line(("spend-today-task", ix), Some(icon), title.clone(), *cost, false).into_any_element()
        })
        .collect();
    if tasks.len() > NAMED {
        let rest: f64 = tasks.iter().skip(NAMED).map(|(.., cost)| cost).sum();
        let more = tasks.len() - NAMED;
        rows.push(line(("spend-today-more", 0), None, format!("{more} more task{}", if more == 1 { "" } else { "s" }), rest, true).into_any_element());
    }
    let settings_popups = popups.clone();
    div()
        .flex()
        .flex_col()
        .w(px(WIDTH))
        .bg(t.raised_bg)
        .border_1()
        .border_color(t.veil(0x1f))
        .rounded(px(12.))
        .shadow(vec![t.drop_shadow(16., 40., 0xb0)])
        .overflow_hidden()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .py(px(12.))
                .px(px(14.))
                .border_b_1()
                .border_color(t.veil(0x0f))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .child(div().text_size(px(15.)).line_height(px(18.)).font_weight(FontWeight::SEMIBOLD).text_color(t.text).child(format!("{} today", super::usd(spent))))
                        .child(div().flex_1())
                        .children(limit.map(|limit| div().text_size(px(12.)).text_color(t.text_muted).child(format!("of {}", super::usd_short(limit))))),
                )
                .when(limit.is_some(), |this| {
                    this.child(div().w_full().h(px(4.)).rounded(px(2.)).bg(t.veil(0x1a)).child(div().h_full().w(relative(share)).rounded(px(2.)).bg(fill)))
                })
                .when(unpriced > 0, |this| {
                    let price_popups = popups.clone();
                    this.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(Icon::new(IconName::TriangleAlert).size(px(12.)).text_color(t.yellow))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(12.))
                                    .text_color(t.text_secondary)
                                    .child(format!("{}: counted as $0, the limit can't see it", super::not_priced(unpriced))),
                            )
                            .child(
                                div()
                                    .id("spend-today-set-price")
                                    .control(accesskit::Role::Link, "Set a price", &t)
                                    .flex_none()
                                    .text_size(px(12.))
                                    .text_color(t.blue)
                                    .cursor_pointer()
                                    .hover(|this| this.underline())
                                    .on_click(move |_, window, cx| {
                                        let _ = price_popups.update(cx, |popups, cx| popups.close(window, cx));
                                        super::page::open_prices(window, cx);
                                    })
                                    .child("Set a price"),
                            ),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .py(px(8.))
                .px(px(14.))
                .border_b_1()
                .border_color(t.veil(0x0f))
                .child(div().text_size(px(11.5)).line_height(px(14.)).font_weight(FontWeight::MEDIUM).text_color(t.text_secondary).child("Most today"))
                .when(rows.is_empty(), |this| this.child(div().py(px(5.)).text_size(px(12.5)).text_color(t.text_muted).child("Nothing yet")))
                .children(rows),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .py(px(10.))
                .px(px(14.))
                .child(div().text_size(px(11.5)).text_color(t.text_muted).child("Resets at midnight"))
                .child(div().flex_1())
                .child(
                    div()
                        .id("spend-today-settings")
                        .control(accesskit::Role::Link, "Spending settings", &t)
                        .text_size(px(12.))
                        .text_color(t.blue)
                        .cursor_pointer()
                        .hover(|this| this.underline())
                        .on_click(move |_, window, cx| {
                            let _ = settings_popups.update(cx, |popups, cx| popups.close(window, cx));
                            super::page::open(window, cx);
                        })
                        .child("Spending settings"),
                ),
        )
        .into_any_element()
}

/// What a task's agents cost: (role, name, model, cost). The lead's line
/// is its own spend; each agent reports its own.
pub fn by_agent(session: &AgentSession, cx: &App) -> Vec<(Option<Role>, String, String, f64)> {
    let lead = session.usage().cost_usd.unwrap_or(0.);
    let agents = session.subagents();
    let model_name = |id: Option<&str>| -> String {
        let Some(id) = id else { return String::new() };
        crate::tasks::model_choices(cx)
            .iter()
            .find(|choice| &*choice.id == id)
            .map_or_else(|| id.rsplit('/').next().unwrap_or(id).to_string(), |choice| choice.name.to_string())
    };
    let mut lines: Vec<(Option<Role>, String, String, f64)> = agents
        .iter()
        .map(|agent| {
            (Some(crate::tasks::agent_role(agent)), agent.name.clone(), model_name(agent.model.as_deref()), agent.usage.cost_usd.unwrap_or(0.))
        })
        .collect();
    lines.insert(0, (None, "Lead".into(), model_name(session.models().0.as_deref()), lead));
    lines
}

/// The Plan card's "6m · $0.41": a chip that opens what the task cost, and
/// the card it opens. The card goes in the plan's head (made `relative`):
/// it hangs under it, as wide as the plan, 6 px down (sheet 156515 "What a
/// task cost").
pub fn task_cost_chip(session: &Entity<AgentSession>, text: String, t: &Tokens, window: &mut Window, cx: &mut App) -> (AnyElement, Option<AnyElement>) {
    let key = SharedString::from(format!("task-cost-{}", session.entity_id()));
    let open = window.use_keyed_state(key.clone(), cx, |_, _| false);
    let shown = *open.read(cx);
    let toggle = open.clone();
    let chip = div()
        .id(key)
        .control(accesskit::Role::Button, format!("{text}, what this task cost"), t)
        .aria_expanded(shown)
        .flex()
        .flex_none()
        .items_center()
        .py(px(1.))
        .px(px(6.))
        .rounded(px(5.))
        .bg(t.veil(0x1f))
        .cursor_pointer()
        .hover(|this| this.bg(t.veil(0x29)))
        .text_size(px(11.5))
        .text_color(t.text)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, _, cx| {
            toggle.update(cx, |open, cx| {
                *open = !*open;
                cx.notify();
            })
        })
        .child(text)
        .into_any_element();
    if !shown {
        return (chip, None);
    }
    let card = task_cost_card(session.read(cx), super::limit_of(session, cx), t, cx);
    let close = open.clone();
    // Over the plan's 1 px border on either side, so its edges are the
    // plan's; painted over what follows.
    let hanging = div()
        .absolute()
        .top(relative(1.))
        .left(px(-1.))
        .right(px(-1.))
        .mt(px(6.))
        .child(
            deferred(
                div()
                    .id("task-cost-card")
                    .occlude()
                    .on_mouse_down_out(move |_, _, cx| {
                        close.update(cx, |open, cx| {
                            *open = false;
                            cx.notify();
                        })
                    })
                    .child(card),
            )
            .with_priority(2),
        )
        .into_any_element();
    (chip, Some(hanging))
}

fn task_cost_card(session: &AgentSession, limit: Option<f64>, t: &Tokens, cx: &App) -> AnyElement {
    let title = crate::tasks::title(session);
    let total = super::live_cost(session);
    let rows = by_agent(session, cx).into_iter().enumerate().map(|(ix, (role, name, model, cost))| {
        let icon = match role {
            Some(role) => role_icon(role, 15., t).into_any_element(),
            None => Icon::new(IconName::Bot).size(px(15.)).text_color(t.blue).into_any_element(),
        };
        div()
            .id(("task-cost-agent", ix))
            .flex()
            .items_center()
            .gap(px(8.))
            .py(px(5.))
            .child(icon)
            .child(div().flex_none().text_size(px(12.5)).text_color(t.text).child(name))
            .child(div().flex_1().min_w_0().truncate().text_size(px(11.5)).text_color(t.text_muted).child(model))
            .child(div().flex_none().text_size(px(12.5)).text_color(t.text).child(super::usd(cost)))
    });
    let share = limit.map_or(0., |limit| (total / limit).min(1.)) as f32;
    div()
        .flex()
        .flex_col()
        .w_full()
        .bg(t.raised_bg)
        .border_1()
        .border_color(t.veil(0x1f))
        .rounded(px(12.))
        .shadow(vec![t.drop_shadow(16., 40., 0xb0)])
        .overflow_hidden()
        .child(
            div()
                .flex()
                .flex_col()
                .py(px(10.))
                .px(px(14.))
                .child(div().text_size(px(11.5)).line_height(px(14.)).font_weight(FontWeight::MEDIUM).text_color(t.text_secondary).child(format!("{title} so far")))
                .children(rows),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .pt(px(9.))
                .pb(px(10.))
                .px(px(14.))
                .border_t_1()
                .border_color(t.veil(0x12))
                .child(div().text_size(px(11.5)).text_color(t.text_muted).child(match limit {
                    Some(limit) => format!("Per-task limit {}", super::usd_short(limit)),
                    None => "No per-task limit".into(),
                }))
                .child(div().flex_1())
                .when(limit.is_some(), |this| {
                    this.child(
                        div().w(px(120.)).h(px(4.)).rounded(px(2.)).bg(t.veil(0x1a)).child(
                            div().h_full().w(relative(share)).rounded(px(2.)).bg(if share >= 1. { t.red } else { t.blue }),
                        ),
                    )
                }),
        )
        .into_any_element()
}
