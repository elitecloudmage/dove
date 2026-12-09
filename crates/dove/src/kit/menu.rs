//! The drawn menu every right-click and dropdown in the design uses
//! ("Editor menus · every submenu"): a raised card of 26px rows with an
//! icon, a label, muted detail after it, a mono shortcut at the right and a
//! chevron for a submenu. AI rows are purple with sparkles; agent rows wear
//! their role's mark. Sections ("RUST ANALYZER"), separators and a bold
//! header ("3 lines selected  gutter.rs 46–48") split the rows.
//!
//! A [`Menu`] is an entity its owner keeps while it is open and draws with
//! [`menu_overlay`]; it emits [`MenuEvent::Dismissed`] when it closes, by a
//! choice, Escape or a click outside. Keys: ↑↓ move over the rows that can
//! be chosen, Enter chooses, → opens a submenu and ← or Escape closes it.
//! Typing filters the rows ("Keyboard only, and screen readers": "dup  2
//! of 8"); Backspace takes a letter back and Escape clears it.

use std::{cell::Cell, rc::Rc};

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Role;
use crate::theme::{Tokens, tokens};

type Handler = Rc<dyn Fn(&mut Window, &mut App)>;

/// Row height, separator height, section height and header height: the
/// design's 26, 9, 23 and 26 px, with the card's 1px gap between them.
const ROW: f32 = 26.;
const SEPARATOR: f32 = 9.;
const SECTION: f32 = 23.;
const HEADER: f32 = 26.;
const GAP: f32 = 1.;
/// The card's padding and its border.
const PAD: f32 = 5.;
const BORDER: f32 = 1.;
/// A submenu overlaps its parent by this much.
const SUBMENU_OVERLAP: f32 = 4.;
/// Room kept between a menu and the window's edges (10402: a menu that
/// would run off the bottom ends 12px above it).
const MARGIN: f32 = 12.;

/// How a row's label reads.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Tone {
    #[default]
    Plain,
    /// Purple, with sparkles.
    Ai,
    /// Red: it stops or throws something away.
    Danger,
    /// An agent: its role's mark before the label.
    Role(Role),
    /// The shown one of several (the open tab): its icon blue.
    Current,
    /// It keeps something (an agent's change): its icon green.
    Positive,
}

/// What is drawn at a row's right end besides the shortcut.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Check {
    #[default]
    None,
    /// A muted mono "✓" (a picked branch, an indent).
    Mark,
    /// Lucide's check (a layout choice).
    Icon,
}

/// One entry of a menu.
#[derive(Clone)]
pub struct MenuItem {
    kind: Kind,
}

#[derive(Clone)]
enum Kind {
    Row(Row),
    Separator,
    Section(SharedString),
    Header { icon: Option<(IconName, f32, Option<Role>)>, label: SharedString, detail: Option<SharedString> },
    /// What was typed to filter the rows, and how many of all match.
    Filter { typed: SharedString, found: usize, of: usize },
}

#[derive(Clone, Default)]
struct Row {
    label: SharedString,
    icon: Option<(IconName, f32)>,
    /// A provider's logo (an svg path) in the icon's place ("Change model").
    logo: Option<&'static str>,
    detail: Option<SharedString>,
    kbd: Option<SharedString>,
    tone: Tone,
    disabled: bool,
    check: Check,
    on_select: Option<Handler>,
    submenu: Option<Vec<MenuItem>>,
    submenu_width: Option<f32>,
}

impl MenuItem {
    /// A row that can be chosen.
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self { kind: Kind::Row(Row { label: label.into(), ..Row::default() }) }
    }

    /// A thin rule between groups of rows.
    pub fn separator() -> Self {
        Self { kind: Kind::Separator }
    }

    /// A group's caps label ("RUST ANALYZER").
    pub fn section(label: impl Into<SharedString>) -> Self {
        Self { kind: Kind::Section(label.into()) }
    }

    /// The menu's bold first line with muted detail after it ("3 lines
    /// selected  gutter.rs 46–48").
    pub fn header(label: impl Into<SharedString>, detail: Option<SharedString>) -> Self {
        Self { kind: Kind::Header { icon: None, label: label.into(), detail } }
    }

    /// A header led by an agent's mark ("✎ Worker's change").
    pub fn role_header(role: Role, label: impl Into<SharedString>, detail: Option<SharedString>) -> Self {
        Self { kind: Kind::Header { icon: Some((role.icon(), 13., Some(role))), label: label.into(), detail } }
    }

    fn row(mut self, change: impl FnOnce(&mut Row)) -> Self {
        if let Kind::Row(row) = &mut self.kind {
            change(row);
        }
        self
    }

    /// An icon before the label at the design's size for it (13 for
    /// sparkles and pencils, 15 for most, 19 for the bot).
    pub fn icon(self, icon: IconName) -> Self {
        let size = match icon {
            IconName::Sparkles | IconName::Pencil | IconName::ExternalLink | IconName::FileText => 13.,
            IconName::Check => 14.,
            IconName::Bot => 19.,
            _ => 15.,
        };
        self.row(|row| row.icon = Some((icon, size)))
    }

    /// A provider's logo before the label, at the design's 12px ("brand/
    /// anthropic" before "Change model").
    pub fn logo(self, logo: Option<&'static str>) -> Self {
        self.row(|row| row.logo = logo)
    }

    /// Muted text after the label ("as context", "free now", "↑2").
    pub fn detail(self, detail: impl Into<SharedString>) -> Self {
        let detail = detail.into();
        self.row(|row| row.detail = Some(detail))
    }

    /// The shortcut, mono at the right ("Ctrl Shift F12").
    pub fn kbd(self, keys: impl Into<SharedString>) -> Self {
        let keys = keys.into();
        self.row(|row| row.kbd = Some(keys))
    }

    /// A red row ("Stop"): label and icon in red.
    pub fn danger(self) -> Self {
        self.row(|row| row.tone = Tone::Danger)
    }

    /// A purple AI row with sparkles.
    pub fn ai(self) -> Self {
        self.row(|row| {
            row.tone = Tone::Ai;
            row.icon = Some((IconName::Sparkles, 13.));
        })
    }

    /// An agent's row, led by its role's mark.
    pub fn role(self, role: Role) -> Self {
        let size = if role == Role::Worker { 13. } else { 15. };
        self.row(|row| {
            row.tone = Tone::Role(role);
            row.icon = Some((role.icon(), size));
        })
    }

    /// The row for what is shown now (the tab in front): its icon blue,
    /// the label as it is.
    pub fn current(self) -> Self {
        self.row(|row| row.tone = Tone::Current)
    }

    /// A row that keeps something (12128's Keep): its icon green.
    pub fn positive(self) -> Self {
        self.row(|row| row.tone = Tone::Positive)
    }

    pub fn disabled(self, disabled: bool) -> Self {
        self.row(|row| row.disabled = disabled)
    }

    /// A muted "✓" at the right when `checked`.
    pub fn checked(self, checked: bool) -> Self {
        self.row(|row| row.check = if checked { Check::Mark } else { Check::None })
    }

    /// Lucide's check at the right when `checked`.
    pub fn check_icon(self, checked: bool) -> Self {
        self.row(|row| row.check = if checked { Check::Icon } else { Check::None })
    }

    pub fn on_select(self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        let handler: Handler = Rc::new(handler);
        self.row(|row| row.on_select = Some(handler))
    }

    /// Rows that open beside this one.
    pub fn submenu(self, items: Vec<MenuItem>) -> Self {
        self.row(|row| row.submenu = Some(items))
    }

    /// The submenu's width (256 unless told).
    pub fn submenu_width(self, width: f32) -> Self {
        self.row(|row| row.submenu_width = Some(width))
    }

    /// Whether ↑↓ stop on it: a row that is not disabled.
    fn choosable(&self) -> bool {
        matches!(&self.kind, Kind::Row(row) if !row.disabled)
    }

    fn height(&self) -> f32 {
        match self.kind {
            Kind::Row(_) | Kind::Filter { .. } => ROW,
            Kind::Separator => SEPARATOR,
            Kind::Section(_) => SECTION,
            Kind::Header { .. } => HEADER,
        }
    }
}

/// The rows typing `filter` leaves: those whose label holds it, case
/// aside, by index (every item while nothing is typed).
fn matching(items: &[MenuItem], filter: &str) -> Vec<usize> {
    if filter.is_empty() {
        return (0..items.len()).collect();
    }
    let filter = filter.to_lowercase();
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| matches!(&item.kind, Kind::Row(row) if row.label.to_lowercase().contains(&filter)))
        .map(|(ix, _)| ix)
        .collect()
}

/// What a menu filtered by `filter` draws: the filter's line, then the rows
/// it leaves; each with its index among `items` (none for the filter's).
fn filtered_view(items: &[MenuItem], filter: &str) -> Vec<(Option<usize>, MenuItem)> {
    if filter.is_empty() {
        return items.iter().cloned().enumerate().map(|(ix, item)| (Some(ix), item)).collect();
    }
    let found = matching(items, filter);
    let of = items.iter().filter(|item| matches!(item.kind, Kind::Row(_))).count();
    let mut view = vec![(None, MenuItem { kind: Kind::Filter { typed: filter.to_string().into(), found: found.len(), of } })];
    view.extend(found.into_iter().map(|ix| (Some(ix), items[ix].clone())));
    view
}

/// The top of each item inside a menu card, from the card's top edge.
fn item_tops(items: &[MenuItem]) -> Vec<f32> {
    let mut top = BORDER + PAD;
    items
        .iter()
        .map(|item| {
            let this = top;
            top += item.height() + GAP;
            this
        })
        .collect()
}

/// The card's height: its items at their tops, then the padding and the
/// border. Items are placed at these numbers rather than by a flex gap,
/// which rounds each 1px gap down to whole device pixels and would leave a
/// 21-row menu 6px short at a 2.5 scale.
fn card_height(items: &[MenuItem]) -> f32 {
    let content: f32 = items.iter().map(MenuItem::height).sum::<f32>() + GAP * items.len().saturating_sub(1) as f32;
    content + 2. * (PAD + BORDER)
}

/// The next choosable item from `from` in `step`'s direction, wrapping.
fn next_choosable(items: &[MenuItem], from: Option<usize>, step: isize) -> Option<usize> {
    let len = items.len() as isize;
    if len == 0 {
        return None;
    }
    let mut ix = match from {
        Some(ix) => ix as isize,
        None if step > 0 => -1,
        None => len,
    };
    for _ in 0..len {
        ix = (ix + step).rem_euclid(len);
        if items[ix as usize].choosable() {
            return Some(ix as usize);
        }
    }
    None
}

/// The x of a submenu `width` wide beside a menu at `left`..`right`, in
/// a window `viewport` wide: to the right, or to the left when it would
/// leave the window.
fn submenu_left(left: f32, right: f32, width: f32, viewport: f32) -> f32 {
    let beside = right - SUBMENU_OVERLAP;
    if beside + width <= viewport - MARGIN { beside } else { (left + SUBMENU_OVERLAP - width).max(MARGIN) }
}

/// The y of a submenu `height` tall that would start at `top` in a window
/// `viewport` tall: there, or moved up to end [`MARGIN`] above its bottom.
fn submenu_top(top: f32, height: f32, viewport: f32) -> f32 {
    top.min(viewport - MARGIN - height).max(MARGIN)
}

pub enum MenuEvent {
    /// The menu closed: a row was chosen, or Escape, or a click outside.
    Dismissed,
    /// A submenu gave the keys back to its parent (← or Escape).
    Back,
}

/// An open menu. Its owner keeps the entity, draws it with
/// [`menu_overlay`] and drops it on [`MenuEvent::Dismissed`].
pub struct Menu {
    items: Vec<MenuItem>,
    width: f32,
    position: Point<Pixels>,
    anchor: Anchor,
    /// The row the pointer or the keys are on.
    highlighted: Option<usize>,
    /// The open submenu, for the row at that index.
    submenu: Option<(usize, Entity<Menu>, Subscription)>,
    focus_handle: FocusHandle,
    /// Where the card was drawn, for placing a submenu and telling a click
    /// in it from one outside.
    bounds: Rc<Cell<Bounds<Pixels>>>,
    /// A submenu: placed by its parent, not anchored.
    nested: bool,
    /// What was typed to filter the rows.
    filter: String,
    /// What had the keys before the menu took them: they go back there
    /// when it closes.
    previous: Option<FocusHandle>,
}

impl EventEmitter<MenuEvent> for Menu {}

impl Focusable for Menu {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Menu {
    /// A menu of `items` whose `anchor` corner is at `position` (window
    /// coordinates), kept inside the window. It takes the keys.
    pub fn new(items: Vec<MenuItem>, position: Point<Pixels>, anchor: Anchor, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let previous = window.focused(cx);
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);
        Self {
            items,
            width: 280.,
            position,
            anchor,
            highlighted: None,
            submenu: None,
            focus_handle,
            bounds: Rc::new(Cell::new(Bounds::default())),
            nested: false,
            filter: String::new(),
            previous,
        }
    }

    /// The card's width (280 unless told).
    pub fn width(mut self, width: f32) -> Self {
        self.width = width;
        self
    }

    /// Highlight row `ix` as the menu opens: the row Enter takes (12128's
    /// Keep).
    pub fn highlight(mut self, ix: usize) -> Self {
        self.highlighted = self.items.get(ix).is_some_and(MenuItem::choosable).then_some(ix);
        self
    }

    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The keys go back where they were, unless something else took
        // them meanwhile (a click elsewhere, the owner's own field).
        if !self.nested
            && self.focus_handle.contains_focused(window, cx)
            && let Some(previous) = &self.previous
        {
            previous.focus(window, cx);
        }
        self.submenu = None;
        cx.emit(MenuEvent::Dismissed);
    }

    /// Choose item `ix`: run it, or open its submenu (with the keys when
    /// chosen by key).
    fn choose(&mut self, ix: usize, by_key: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(MenuItem { kind: Kind::Row(row) }) = self.items.get(ix) else {
            return;
        };
        if row.disabled {
            return;
        }
        if row.submenu.is_some() {
            self.open_submenu(ix, by_key, window, cx);
            return;
        }
        let handler = row.on_select.clone();
        self.dismiss(window, cx);
        if let Some(handler) = handler {
            // After the menu's owner has let it go.
            window.defer(cx, move |window, cx| handler(window, cx));
        }
    }

    fn open_submenu(&mut self, ix: usize, focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((open, menu, _)) = &self.submenu
            && *open == ix
        {
            if focus {
                let menu = menu.clone();
                menu.update(cx, |menu, cx| {
                    menu.highlighted = next_choosable(&menu.items, None, 1);
                    menu.focus_handle.focus(window, cx);
                    cx.notify();
                });
            }
            return;
        }
        let Some(MenuItem { kind: Kind::Row(row) }) = self.items.get(ix) else {
            return;
        };
        let Some(items) = row.submenu.clone() else {
            return;
        };
        let width = row.submenu_width.unwrap_or(256.);
        let parent = self.focus_handle.clone();
        let menu = cx.new(|cx| {
            let mut menu = Menu::new(items, Point::default(), Anchor::TopLeft, window, cx).width(width);
            menu.nested = true;
            menu.highlighted = focus.then(|| next_choosable(&menu.items, None, 1)).flatten();
            menu
        });
        if !focus {
            parent.focus(window, cx);
        }
        let subscription = cx.subscribe_in(&menu, window, |this, _, event: &MenuEvent, window, cx| match event {
            MenuEvent::Dismissed => this.dismiss(window, cx),
            MenuEvent::Back => {
                this.submenu = None;
                this.focus_handle.focus(window, cx);
                cx.notify();
            }
        });
        self.submenu = Some((ix, menu, subscription));
        cx.notify();
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let modifiers = &keystroke.modifiers;
        let typing = !(modifiers.control || modifiers.alt || modifiers.platform || modifiers.function);
        // Typing filters the rows; Backspace and Escape undo it.
        let typed = match keystroke.key.as_str() {
            "backspace" if typing && !self.filter.is_empty() => {
                self.filter.pop();
                true
            }
            "escape" if !self.filter.is_empty() => {
                self.filter.clear();
                true
            }
            "space" if typing && !self.filter.is_empty() => {
                self.filter.push(' ');
                true
            }
            "up" | "down" | "left" | "right" | "enter" | "space" | "escape" | "tab" | "backspace" => false,
            _ => match keystroke.key_char.as_deref() {
                Some(text) if typing && !text.is_empty() && !text.chars().any(char::is_control) => {
                    self.filter.push_str(text);
                    true
                }
                _ => false,
            },
        };
        if typed {
            self.submenu = None;
            self.highlighted = matching(&self.items, &self.filter).into_iter().find(|ix| self.items[*ix].choosable());
            cx.stop_propagation();
            cx.notify();
            return;
        }
        let step = match keystroke.key.as_str() {
            "up" => -1,
            "down" => 1,
            "enter" | "space" => {
                if let Some(ix) = self.highlighted {
                    self.choose(ix, true, window, cx);
                }
                cx.stop_propagation();
                return;
            }
            "right" => {
                if let Some(ix) = self.highlighted {
                    self.open_submenu(ix, true, window, cx);
                }
                cx.stop_propagation();
                return;
            }
            "left" if self.nested => {
                cx.emit(MenuEvent::Back);
                cx.stop_propagation();
                return;
            }
            "escape" => {
                if self.nested {
                    cx.emit(MenuEvent::Back);
                } else {
                    self.dismiss(window, cx);
                }
                cx.stop_propagation();
                return;
            }
            _ => return,
        };
        self.highlighted = if self.filter.is_empty() {
            next_choosable(&self.items, self.highlighted, step)
        } else {
            // Over the rows the filter leaves, wrapping.
            let rows: Vec<usize> = matching(&self.items, &self.filter).into_iter().filter(|ix| self.items[*ix].choosable()).collect();
            let at = self.highlighted.and_then(|ix| rows.iter().position(|row| *row == ix));
            let next = match at {
                Some(at) => (at as isize + step).rem_euclid(rows.len().max(1) as isize) as usize,
                None if step > 0 => 0,
                None => rows.len().saturating_sub(1),
            };
            rows.get(next).copied()
        };
        cx.stop_propagation();
        cx.notify();
    }

    /// Row `ix`; `icon_column` keeps a 14px place for a missing icon, so
    /// labels line up in a menu where some rows have one (12875's Peek and
    /// Git have none, and their labels start at the padding).
    fn render_row(&self, ix: usize, row: &Row, icon_column: bool, t: &Tokens, cx: &mut Context<Self>) -> AnyElement {
        let highlighted = self.highlighted == Some(ix)
            || self.submenu.as_ref().is_some_and(|(open, _, _)| *open == ix);
        let label_color = match (row.disabled, row.tone) {
            (true, _) => t.text_faint,
            (false, Tone::Ai) => t.purple,
            (false, Tone::Danger) => t.red,
            (false, _) => t.text,
        };
        let icon_color = match row.tone {
            _ if row.disabled => t.text_faint,
            Tone::Ai => t.purple,
            Tone::Danger => t.red,
            Tone::Role(role) => role.color(t),
            Tone::Current => t.blue,
            Tone::Positive => t.green,
            Tone::Plain => t.text_secondary,
        };
        let has_submenu = row.submenu.is_some();
        let disabled = row.disabled;
        // A hint with nothing after it runs into the row's right padding, to
        // the card's edge (15832's "keeps this chat" would be cut otherwise).
        let open_end = row.detail.is_some() && row.check == Check::None && row.kbd.is_none() && !has_submenu;
        // A screen reader hears the row and what is muted after it.
        let spoken: SharedString = match &row.detail {
            Some(detail) => format!("{}, {detail}", row.label).into(),
            None => row.label.clone(),
        };
        h_flex_row()
            .id(("menu-row", ix))
            .role(accesskit::Role::MenuItem)
            .aria_label(spoken)
            .aria_selected(highlighted)
            .when(disabled, |this| this.aria_disabled(true))
            .when(has_submenu, |this| this.aria_expanded(self.submenu.as_ref().is_some_and(|(open, _, _)| *open == ix)))
            .h(px(ROW))
            .px(px(9.))
            .when(open_end, |this| this.pr_0())
            .gap(px(9.))
            .rounded(px(6.))
            .when(highlighted, |this| this.bg(t.veil(0x17)))
            .when(!disabled, |this| this.cursor_pointer())
            .when_some(row.icon, |this, (icon, size)| {
                this.child(Icon::new(icon).flex_none().size(px(size)).text_color(icon_color))
            })
            .when_some(row.logo, |this, logo| this.child(Icon::default().path(logo).flex_none().size(px(12.)).text_color(icon_color)))
            .when(row.icon.is_none() && row.logo.is_none() && icon_column, |this| this.child(div().flex_none().w(px(14.))))
            .child(div().flex_none().text_size(px(12.5)).text_color(label_color).whitespace_nowrap().child(row.label.clone()))
            .when_some(row.detail.clone(), |this, detail| {
                let hint = div().text_size(px(11.5)).text_color(t.text_muted).child(detail);
                // At the open end it runs whole, a px or two into the card's
                // padding if it must (15832); elsewhere it gives way.
                this.child(if open_end { hint.flex_none().whitespace_nowrap() } else { hint.min_w_0().truncate() })
            })
            .child(div().flex_1())
            // The check goes before the shortcut (62967's run menu: "✓ F5").
            .when(row.check == Check::Mark, |this| this.child(super::keys("✓", None, t)))
            .when(row.check == Check::Icon, |this| {
                this.child(Icon::new(IconName::Check).flex_none().size(px(14.)).text_color(t.text_secondary))
            })
            .when_some(row.kbd.clone(), |this, kbd| this.child(super::keys(kbd, None, t)))
            .when(has_submenu, |this| {
                this.child(Icon::new(IconName::ChevronRight).flex_none().size(px(12.)).text_color(t.text_muted))
            })
            .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
                if !*hovered {
                    return;
                }
                this.highlighted = (!disabled).then_some(ix);
                if has_submenu && !disabled {
                    this.open_submenu(ix, false, window, cx);
                } else if this.submenu.is_some() {
                    this.submenu = None;
                }
                cx.notify();
            }))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                this.choose(ix, false, window, cx);
            }))
            .into_any_element()
    }
}

/// A row: items centred, laid out left to right.
fn h_flex_row() -> Div {
    div().flex().flex_row().items_center().flex_none().w_full()
}

impl Render for Menu {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = tokens(cx);
        let bounds_cell = self.bounds.clone();
        let view = filtered_view(&self.items, &self.filter);
        let view_items: Vec<MenuItem> = view.iter().map(|(_, item)| item.clone()).collect();
        let tops = item_tops(&view_items);
        let submenu = self.submenu.as_ref().map(|(ix, menu, _)| {
            let bounds = self.bounds.get();
            let width = menu.read(cx).width;
            let viewport = f32::from(window.viewport_size().width);
            let left = submenu_left(f32::from(bounds.left()), f32::from(bounds.right()), width, viewport) - f32::from(bounds.left());
            // Its first row level with the row that opened it; under a
            // section label, 3px below it (10402's Refactor, 11325's Give:
            // the card 27px above the row).
            let lead = menu.read(cx).items.first().map_or(0., |first| match first.kind {
                Kind::Section(_) | Kind::Header { .. } => first.height() + GAP - 3.,
                _ => 0.,
            });
            // Moved up as far as it must to end MARGIN above the window's
            // bottom (12875's Git opened from 10402's low menu).
            let row_top = view.iter().position(|(origin, _)| *origin == Some(*ix)).map_or(0., |at| tops[at]);
            let window_top = f32::from(bounds.top()) + row_top - BORDER - PAD - lead;
            let viewport_height = f32::from(window.viewport_size().height);
            let top = submenu_top(window_top, card_height(&menu.read(cx).items), viewport_height) - f32::from(bounds.top());
            div().absolute().left(px(left)).top(px(top)).child(menu.clone())
        });
        let open_submenu_bounds = self.submenu.as_ref().map(|(_, menu, _)| menu.read(cx).bounds.clone());
        let nested = self.nested;
        let icon_column = self.items.iter().any(|item| matches!(&item.kind, Kind::Row(row) if row.icon.is_some() || row.logo.is_some()));
        div()
            .id("menu")
            .role(accesskit::Role::Menu)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key))
            .relative()
            .w(px(self.width))
            .h(px(card_height(&view_items)))
            .font_family(t.ui_font.clone())
            .text_color(t.text)
            .when(!nested, |this| {
                this.on_mouse_down_out(cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    // A click in the open submenu is inside the menu.
                    if open_submenu_bounds.as_ref().is_some_and(|bounds| bounds.get().contains(&event.position)) {
                        return;
                    }
                    this.dismiss(window, cx);
                }))
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            // The bounds are the card's outer edge, border included.
            .child(
                canvas(move |bounds, _, _| bounds_cell.set(bounds), |_, _, _, _| {})
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full(),
            )
            // The card is a sibling of the submenu, not its parent: a parent's
            // border is painted over its children, and 12875's submenus
            // cover the menu's edge.
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .p(px(PAD))
                    .bg(t.raised_bg)
                    .border_1()
                    .border_color(t.veil(0x1f))
                    .rounded(px(10.))
                    .shadow(vec![Tokens::drop_shadow(&t, 14., 36., 0xb0)])
                    .children(view.iter().enumerate().map(|(at, (origin, item))| {
                // At its top inside the padding box.
                let place = div().absolute().left(px(PAD)).right(px(PAD)).top(px(tops[at] - BORDER));
                place.child(match &item.kind {
                Kind::Row(row) => self.render_row(origin.unwrap_or(at), row, icon_column, &t, cx),
                Kind::Filter { typed, found, of } => h_flex_row()
                    .h(px(ROW))
                    .px(px(9.))
                    .gap(px(8.))
                    .rounded(px(6.))
                    .bg(t.veil(0x0a))
                    .child(Icon::new(IconName::Search).flex_none().size(px(13.)).text_color(t.text_secondary))
                    .child(div().flex_none().text_size(px(12.5)).text_color(t.text).whitespace_nowrap().child(typed.clone()))
                    .child(div().flex_none().w(px(1.5)).h(px(15.)).bg(t.blue))
                    .child(div().flex_1())
                    .child(div().flex_none().text_size(px(11.)).text_color(t.text_muted).child(format!("{found} of {of}")))
                    .into_any_element(),
                Kind::Separator => div()
                    .flex_none()
                    .h(px(SEPARATOR))
                    .px(px(6.))
                    .flex()
                    .items_center()
                    .child(div().w_full().h(px(1.)).bg(t.veil(0x14)))
                    .into_any_element(),
                Kind::Section(label) => div()
                    .flex_none()
                    .h(px(SECTION))
                    .pt(px(7.))
                    .pb(px(3.))
                    .px(px(9.))
                    .text_size(px(10.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_muted)
                    .whitespace_nowrap()
                    .child(SharedString::from(label.to_uppercase()))
                    .into_any_element(),
                Kind::Header { icon, label, detail } => h_flex_row()
                    .h(px(HEADER))
                    .pt(px(6.))
                    .pb(px(5.))
                    .px(px(9.))
                    .gap(px(7.))
                    .when_some(*icon, |this, (icon, size, role)| {
                        let color = role.map_or(t.text_secondary, |role| role.color(&t));
                        this.child(Icon::new(icon).flex_none().size(px(size)).text_color(color))
                    })
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .whitespace_nowrap()
                            .child(label.clone()),
                    )
                    .when_some(detail.clone(), |this, detail| {
                        this.child(div().min_w_0().truncate().text_size(px(11.5)).text_color(t.text_muted).child(detail))
                    })
                    .into_any_element(),
            })
            })),
            )
            .children(submenu)
    }
}

/// Draw `menu` where it opened, above everything else in the window.
pub fn menu_overlay(menu: &Entity<Menu>, cx: &App) -> impl IntoElement {
    let (position, anchor) = {
        let menu = menu.read(cx);
        (menu.position, menu.anchor)
    };
    deferred(
        anchored()
            .position(position)
            .anchor(anchor)
            .snap_to_window_with_margin(px(MARGIN))
            .child(menu.clone()),
    )
    .with_priority(2)
}

#[cfg(test)]
mod tests {
    use super::{MenuItem, card_height, filtered_view, item_tops, matching, next_choosable, submenu_left, submenu_top};

    fn items() -> Vec<MenuItem> {
        vec![
            MenuItem::header("3 lines selected", None),
            MenuItem::new("Ask AI about this").ai(),
            MenuItem::separator(),
            MenuItem::new("Cut").disabled(true),
            MenuItem::section("Rust analyzer"),
            MenuItem::new("Paste"),
        ]
    }

    #[test]
    fn typing_leaves_the_rows_that_say_it() {
        let items = vec![
            MenuItem::header("Node", None),
            MenuItem::new("Duplicate").kbd("Ctrl D"),
            MenuItem::separator(),
            MenuItem::new("Duplicate 3 nodes as a team"),
            MenuItem::new("Delete"),
        ];
        assert_eq!(matching(&items, "DUP"), [1, 3]);
        let view = filtered_view(&items, "dup");
        assert_eq!(view.iter().map(|(origin, _)| *origin).collect::<Vec<_>>(), [None, Some(1), Some(3)], "the filter's line, then the rows");
        assert_eq!(filtered_view(&items, "").len(), items.len());
        assert!(matching(&items, "zz").is_empty());
    }

    #[test]
    fn keys_skip_what_cannot_be_chosen_and_wrap() {
        let items = items();
        assert_eq!(next_choosable(&items, None, 1), Some(1));
        assert_eq!(next_choosable(&items, Some(1), 1), Some(5));
        assert_eq!(next_choosable(&items, Some(5), 1), Some(1));
        assert_eq!(next_choosable(&items, None, -1), Some(5));
        assert_eq!(next_choosable(&items, Some(1), -1), Some(5));
        assert_eq!(next_choosable(&[MenuItem::separator()], None, 1), None);
    }

    #[test]
    fn items_sit_where_the_design_puts_them() {
        // Header 26, row 26, separator 9, row, section 23, row; 1px apart,
        // inside the 1px border and 5px padding: 10402's and 11325's tops.
        assert_eq!(item_tops(&items()), vec![6., 33., 60., 70., 97., 121.]);
    }

    #[test]
    fn the_card_is_as_tall_as_10402s() {
        // 17 rows and 4 separators: 10402's 510px card.
        let mut items = vec![MenuItem::new("row"); 17];
        items.extend(vec![MenuItem::separator(); 4]);
        assert_eq!(card_height(&items), 510.);
        assert_eq!(card_height(&[]), 12.);
    }

    #[test]
    fn a_submenu_opens_left_when_the_right_has_no_room() {
        assert_eq!(submenu_left(499., 779., 256., 1440.), 775.);
        assert_eq!(submenu_left(1100., 1380., 256., 1440.), 1100. + 4. - 256.);
    }

    #[test]
    fn a_submenu_moves_up_to_stay_in_the_window() {
        assert_eq!(submenu_top(400., 100., 900.), 400.);
        // 10402's Git row near the bottom: the card ends 12px above it.
        assert_eq!(submenu_top(842., 120., 900.), 900. - 12. - 120.);
        assert_eq!(submenu_top(842., 2000., 900.), 12.);
    }

    #[test]
    fn escape_gives_the_keys_back_to_what_had_them() {
        use super::*;
        use gpui_test::VisualTestContext;

        /// A pane with the keys that opens a menu, as a terminal does.
        struct Pane {
            focus: FocusHandle,
            menu: Option<(Entity<Menu>, Subscription)>,
        }
        impl Render for Pane {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div().size_full().track_focus(&self.focus).children(self.menu.as_ref().map(|(menu, _)| menu_overlay(menu, cx)))
            }
        }

        let cx = gpui_test::TestAppContext::single();
        let mut pane = None;
        let window = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(crate::theme::ThemeId::ALL[0], cx);
            cx.open_window(WindowOptions::default(), |window, cx| {
                let focus = cx.focus_handle();
                focus.focus(window, cx);
                let view = cx.new(|_| Pane { focus, menu: None });
                pane = Some(view.clone());
                view
            })
            .expect("the test platform opens windows")
        });
        let pane = pane.expect("the window was built");
        let focus = cx.update(|cx| pane.read(cx).focus.clone());
        let mut cx = VisualTestContext::from_window(window.into(), &cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.update(|window, cx| {
            pane.update(cx, |pane, cx| {
                let menu = cx.new(|cx| Menu::new(vec![MenuItem::new("Copy")], point(px(10.), px(10.)), Anchor::TopLeft, window, cx));
                let subscription = cx.subscribe(&menu, |pane, _, _: &MenuEvent, cx| {
                    pane.menu = None;
                    cx.notify();
                });
                pane.menu = Some((menu, subscription));
                cx.notify();
            })
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(!cx.update(|window, _| focus.is_focused(window)), "the menu has the keys");
        cx.simulate_keystrokes("escape");
        assert!(cx.update(|_, cx| pane.read(cx).menu.is_none()), "Escape closed the menu");
        assert!(cx.update(|window, _| focus.is_focused(window)), "the pane has the keys again");
    }
}
