//! Confirmations: a small glass card over the window that asks a question,
//! drawn by dove instead of a native message box.
//!
//! ```ignore
//! let answer = Confirm::new("Discard 2 lines?")
//!     .detail("The picked changes to main.rs are thrown away.")
//!     .danger("Discard")
//!     .cancel("Cancel")
//!     .ask(window, cx);
//! window.spawn(cx, async move |cx| {
//!     if let Some(0) = answer.await { /* discard */ }
//! }).detach();
//! ```
//!
//! The answer is the index of the chosen button, as `Window::prompt`'s is,
//! or `None` when the window went away first. Enter takes the default
//! choice (the cancel one unless [`Confirm::default_choice`] says
//! otherwise), Tab and the arrows move it, Esc and a click outside the card
//! cancel. Focus moves into the card and back where it was. While a card is
//! open the window blocks tooltips ([`Window::block_tooltips`]): one showing
//! hides and none opens, so nothing floats over the question.
//!
//! Every window gets one [`ConfirmLayer`] (a `Root` plugin, see [`init`]); it
//! draws nothing while no question is open.

use std::{cell::RefCell, rc::Rc, time::Duration};

use gpui_kit::base::{Root, RootPlugin};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
#[cfg(automation)]
use serde_json::{Value, json};

use crate::{
    motion,
    theme::{Tokens, tokens},
};

actions!(
    dove_confirm,
    [
        /// Take the highlighted choice.
        Accept,
        /// Cancel the question.
        Dismiss,
        /// Highlight the next choice.
        NextChoice,
        /// Highlight the previous choice.
        PreviousChoice,
    ]
);

/// The card's key context; a dialog of its own that answers keys as the
/// card does takes it too.
pub(crate) const CONTEXT: &str = "DoveConfirm";
/// Above every popover and the hover card (100).
const PRIORITY: usize = 1000;
/// The card's width, when the window has room.
const WIDTH: f32 = 400.;
/// Space kept between the card and the window's edges.
const EDGE: f32 = 16.;
const RADIUS: f32 = 14.;
const FADE_IN: Duration = Duration::from_millis(160);
const FADE_OUT: Duration = Duration::from_millis(110);
/// How far the card rises as it appears.
const RISE: f32 = 8.;

/// Bind the card's keys and give every window opened from now on its layer.
/// Call once at startup, after `gpui_kit::init` and before the first window.
pub fn init(cx: &mut App) {
    let context = Some(CONTEXT);
    cx.bind_keys([
        KeyBinding::new("enter", Accept, context),
        KeyBinding::new("escape", Dismiss, context),
        KeyBinding::new("tab", NextChoice, context),
        KeyBinding::new("right", NextChoice, context),
        KeyBinding::new("shift-tab", PreviousChoice, context),
        KeyBinding::new("left", PreviousChoice, context),
    ]);
    Root::register_plugin::<ConfirmLayer>(cx, ConfirmLayer::new);
}

/// What a button does when taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Plain,
    /// Throws something away: in the danger colour.
    Danger,
    /// Changes nothing: what Esc and a click outside choose.
    Cancel,
}

#[derive(Clone, Debug)]
struct Choice {
    label: SharedString,
    kind: Kind,
}

/// A question and its buttons, in the order they show.
#[derive(Clone, Debug)]
pub struct Confirm {
    title: SharedString,
    detail: Option<SharedString>,
    choices: Vec<Choice>,
    default: Option<usize>,
}

impl Confirm {
    /// A question titled `title` (one short line), without buttons yet.
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self { title: title.into(), detail: None, choices: Vec::new(), default: None }
    }

    /// A line (or a few) under the title.
    pub fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// A button.
    pub fn choice(self, label: impl Into<SharedString>) -> Self {
        self.push(label, Kind::Plain)
    }

    /// A button that throws something away.
    pub fn danger(self, label: impl Into<SharedString>) -> Self {
        self.push(label, Kind::Danger)
    }

    /// The button that changes nothing: Esc and a click outside take it,
    /// and so does Enter unless [`Self::default_choice`] says otherwise.
    /// Without one, the last button is it.
    pub fn cancel(self, label: impl Into<SharedString>) -> Self {
        self.push(label, Kind::Cancel)
    }

    /// Enter takes button `index` (from 0, in the order they were added).
    pub fn default_choice(mut self, index: usize) -> Self {
        self.default = Some(index);
        self
    }

    fn push(mut self, label: impl Into<SharedString>, kind: Kind) -> Self {
        self.choices.push(Choice { label: label.into(), kind });
        self
    }

    /// The button Esc and a click outside take.
    fn cancel_index(&self) -> usize {
        self.choices.iter().position(|choice| choice.kind == Kind::Cancel).unwrap_or(self.choices.len().saturating_sub(1))
    }

    /// The button Enter takes before Tab or an arrow moves it.
    fn default_index(&self) -> usize {
        self.default.filter(|index| *index < self.choices.len()).unwrap_or_else(|| self.cancel_index())
    }

    /// Show the card over `window`. Resolves to the index of the button
    /// taken, or `None` if the window closed first.
    pub fn ask(self, window: &mut Window, cx: &mut App) -> impl Future<Output = Option<usize>> + use<> {
        let (sender, receiver) = smol::channel::bounded(1);
        match window.root::<Root>().flatten().and_then(|root| root.read(cx).plugin::<ConfirmLayer>()) {
            Some(layer) => layer.update(cx, |layer, cx| layer.show(self, sender, window, cx)),
            None => {
                // Every dove window has a Root with the layer (gpui_kit::open_window).
                log::error!("no confirmation layer in this window; \"{}\" was cancelled", self.title);
                let _ = sender.try_send(self.cancel_index());
            }
        }
        async move { receiver.recv().await.ok() }
    }

    /// Take back the question titled `title` if it is still open over
    /// `window` (what it asked about went away): it answers with its cancel
    /// button, as Esc would.
    pub fn withdraw(title: &str, window: &mut Window, cx: &mut App) {
        let Some(layer) = window.root::<Root>().flatten().and_then(|root| root.read(cx).plugin::<ConfirmLayer>()) else {
            return;
        };
        layer.update(cx, |layer, cx| {
            let Some(shown) = layer.shown.as_ref().filter(|shown| !shown.closing && shown.question.title.as_ref() == title) else {
                return;
            };
            let cancel = shown.picker.cancel;
            layer.answer(cancel, window, cx);
        });
    }

    /// Resolves once the question open over `window` is answered; `None`
    /// when none is open. A question asked before that would cancel it.
    pub fn answered(window: &Window, cx: &mut App) -> Option<impl Future<Output = ()> + use<>> {
        let layer = window.root::<Root>().flatten().and_then(|root| root.read(cx).plugin::<ConfirmLayer>())?;
        let (sender, receiver) = smol::channel::bounded::<()>(1);
        layer.update(cx, |layer, _| layer.shown.as_mut().filter(|shown| !shown.closing).map(|shown| shown.waiting.push(sender)))?;
        Some(async move {
            // The sender is dropped once the question is answered.
            let _ = receiver.recv().await;
        })
    }
}

/// A key the card handles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Key {
    Enter,
    Escape,
    Next,
    Previous,
}

/// Which button is highlighted, and what a key does: the card's logic
/// without its drawing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Picker {
    count: usize,
    cancel: usize,
    picked: usize,
}

impl Picker {
    fn new(question: &Confirm) -> Self {
        Self { count: question.choices.len(), cancel: question.cancel_index(), picked: question.default_index() }
    }

    /// The button `key` takes, if it answers the question; Tab and the
    /// arrows move the highlight round.
    fn press(&mut self, key: Key) -> Option<usize> {
        match key {
            Key::Enter => Some(self.picked),
            Key::Escape => Some(self.cancel),
            Key::Next if self.count > 0 => {
                self.picked = (self.picked + 1) % self.count;
                None
            }
            Key::Previous if self.count > 0 => {
                self.picked = (self.picked + self.count - 1) % self.count;
                None
            }
            Key::Next | Key::Previous => None,
        }
    }
}

/// The open question.
struct Shown {
    question: Confirm,
    picker: Picker,
    answer: Option<smol::channel::Sender<usize>>,
    /// What had focus before the card took it.
    restore: Option<FocusHandle>,
    /// Answered, fading out.
    closing: bool,
    /// Dropped once it is answered: what waits for that
    /// ([`Confirm::answered`]).
    waiting: Vec<smol::channel::Sender<()>>,
}

/// A window's confirmation card. Draws nothing while no question is open.
pub struct ConfirmLayer {
    focus: FocusHandle,
    shown: Option<Shown>,
    /// Bumped on every open and close: the animations' ids, and which
    /// fade-out may remove the card.
    generation: u64,
    /// Where each button was last drawn, for `state`.
    buttons: Rc<RefCell<Vec<Bounds<Pixels>>>>,
    _close: Option<Task<()>>,
}

impl RootPlugin for ConfirmLayer {}

impl ConfirmLayer {
    fn new(_: &mut Window, cx: &mut Context<Self>) -> Self {
        Self { focus: cx.focus_handle(), shown: None, generation: 0, buttons: Rc::default(), _close: None }
    }

    fn show(&mut self, question: Confirm, answer: smol::channel::Sender<usize>, window: &mut Window, cx: &mut Context<Self>) {
        // A question still open gets its cancel; the new one keeps the
        // focus to go back to.
        let mut restore = window.focused(cx).filter(|focused| *focused != self.focus);
        if let Some(open) = self.shown.take()
            && !open.closing {
                if let Some(sender) = &open.answer {
                    let _ = sender.try_send(open.picker.cancel);
                }
                restore = open.restore;
            }
        let picker = Picker::new(&question);
        self.shown = Some(Shown { question, picker, answer: Some(answer), restore, closing: false, waiting: Vec::new() });
        self.generation += 1;
        self._close = None;
        self.buttons.borrow_mut().clear();
        // No tooltip shows over the card: one showing hides, none opens.
        window.block_tooltips(true);
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn press(&mut self, key: Key, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shown) = self.shown.as_mut().filter(|shown| !shown.closing) else {
            return;
        };
        match shown.picker.press(key) {
            Some(choice) => self.answer(choice, window, cx),
            None => cx.notify(),
        }
    }

    /// Answer with button `choice`, give focus back and fade out.
    fn answer(&mut self, choice: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shown) = self.shown.as_mut().filter(|shown| !shown.closing) else {
            return;
        };
        if let Some(sender) = shown.answer.take() {
            let _ = sender.try_send(choice);
        }
        shown.closing = true;
        shown.waiting.clear();
        window.block_tooltips(false);
        let restore = shown.restore.take();
        if (self.focus.contains_focused(window, cx) || window.focused(cx).is_none())
            && let Some(restore) = restore {
                restore.focus(window, cx);
            }
        self.generation += 1;
        let fade = motion::duration(FADE_OUT, cx);
        if fade.is_zero() {
            self.shown = None;
        } else {
            let generation = self.generation;
            self._close = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(fade).await;
                let _ = this.update(cx, |this, cx| {
                    if this.generation == generation {
                        this.shown = None;
                        cx.notify();
                    }
                });
            }));
        }
        cx.notify();
    }

    /// The open question and its buttons, for the automation's `state`.
    #[cfg(automation)]
    fn automation_state(&self) -> Value {
        let Some(shown) = self.shown.as_ref().filter(|shown| !shown.closing) else {
            return Value::Null;
        };
        let drawn = self.buttons.borrow();
        let buttons: Vec<Value> = shown
            .question
            .choices
            .iter()
            .enumerate()
            .map(|(index, choice)| {
                let mut button = json!({
                    "label": choice.label.as_ref(),
                    "default": index == shown.picker.picked,
                    "cancel": index == shown.picker.cancel,
                    "danger": choice.kind == Kind::Danger,
                });
                if let Some(bounds) = drawn.get(index) {
                    button["x"] = json!(f32::from(bounds.origin.x));
                    button["y"] = json!(f32::from(bounds.origin.y));
                    button["width"] = json!(f32::from(bounds.size.width));
                    button["height"] = json!(f32::from(bounds.size.height));
                }
                button
            })
            .collect();
        json!({
            "title": shown.question.title.as_ref(),
            "detail": shown.question.detail.as_ref().map(SharedString::as_ref),
            "buttons": buttons,
        })
    }

    fn render_button(&self, index: usize, choice: &Choice, shown: &Shown, t: &Tokens, cx: &mut Context<Self>) -> AnyElement {
        let picked = index == shown.picker.picked;
        let danger = choice.kind == Kind::Danger;
        let (fill, hover, ink, hint_ink) = match (picked, danger) {
            (true, true) => (t.danger, t.danger.opacity(0.85), t.on_primary, t.on_primary.opacity(0.67)),
            (true, false) => (t.primary, t.primary.opacity(0.85), t.on_primary, t.on_primary.opacity(0.67)),
            (false, true) => (t.danger.opacity(0.12), t.danger.opacity(0.2), t.danger, t.danger.opacity(0.67)),
            (false, false) => (t.text.opacity(0.06), t.text.opacity(0.1), t.text, t.text_muted),
        };
        // The keys that take this button: Enter the highlighted one's, Esc
        // the cancel one's.
        let cancel = index == shown.picker.cancel;
        let keys = [picked.then_some("Enter"), cancel.then_some("Esc")];
        let shortcuts = match (picked, cancel) {
            (true, true) => Some("Enter Escape"),
            (true, false) => Some("Enter"),
            (false, true) => Some("Escape"),
            (false, false) => None,
        };
        let drawn = self.buttons.clone();
        h_flex()
            .id(("confirm-choice", index))
            // Focus stays on the card, and the highlighted button is the one
            // a screen reader says is focused: the one Enter takes.
            .role(accesskit::Role::Button)
            .aria_label(choice.label.clone())
            .when_some(shortcuts, |this, shortcuts| this.aria_keyshortcuts(shortcuts))
            .when(picked, |this| this.aria_active_descendant())
            .relative()
            .flex_none()
            .h(px(28.))
            .px(px(10.))
            .gap(px(7.))
            .rounded(px(7.))
            .bg(fill)
            .text_size(px(12.5))
            .text_color(ink)
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .child(choice.label.clone())
            .children(keys.into_iter().flatten().map(|key| div().flex_none().font_family(t.mono_font.clone()).text_size(px(10.5)).text_color(hint_ink).child(key)))
            .child(
                canvas(
                    move |bounds, _, _| {
                        let mut drawn = drawn.borrow_mut();
                        if drawn.len() <= index {
                            drawn.resize(index + 1, Bounds::default());
                        }
                        drawn[index] = bounds;
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                this.answer(index, window, cx);
            }))
            .into_any_element()
    }
}

impl Render for ConfirmLayer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(shown) = self.shown.as_ref() else {
            return div().into_any_element();
        };
        let t = tokens(cx);
        let open = !shown.closing;
        let viewport = window.viewport_size();
        let width = px(WIDTH).min(viewport.width - px(EDGE * 2.)).max(px(0.));
        let glass = Hsla { a: t.popover_bg.a.max(0.94), ..t.popover_bg };

        let detail = shown.question.detail.as_ref().map(|detail| {
            v_flex().gap(px(2.)).children(detail.split('\n').map(|line| {
                if line.is_empty() { div().h(px(6.)) } else { div().child(SharedString::from(line.to_string())) }
            }))
        });
        let buttons: Vec<AnyElement> = shown
            .question
            .choices
            .iter()
            .enumerate()
            .map(|(index, choice)| self.render_button(index, choice, shown, &t, cx))
            .collect();

        let card = v_flex()
            .id("confirm-card")
            .occlude()
            .relative()
            .w(width)
            .max_h(viewport.height - px(EDGE * 2.))
            .pt(px(18.))
            .px(px(20.))
            .pb(px(16.))
            .gap(px(6.))
            .rounded(px(RADIUS))
            .bg(glass)
            .border_1()
            .border_color(t.glass_border)
            .shadow(t.popover_shadows())
            .font_family(t.ui_font.clone())
            .line_height(relative(1.45))
            .cursor_default()
            .child(div().text_size(px(14.)).font_weight(FontWeight::SEMIBOLD).text_color(t.text).child(shown.question.title.clone()))
            .children(detail.map(|detail| detail.text_size(px(12.5)).text_color(t.text_secondary)))
            .child(h_flex().mt(px(10.)).justify_end().gap(px(8.)).children(buttons));

        let fade_in = motion::duration(FADE_IN, cx);
        let fade_out = motion::duration(FADE_OUT, cx);
        let card = match (open, fade_in.is_zero()) {
            (true, false) => card
                .with_animation(("confirm-in", self.generation), Animation::new(fade_in).with_easing(ease_out_quint()), |card, delta| {
                    card.top(px(RISE * (1. - delta)))
                })
                .into_any_element(),
            _ => card.into_any_element(),
        };

        let overlay = div()
            .id("confirm-overlay")
            .absolute()
            .inset_0()
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            // What holds the focus is the dialog a screen reader announces:
            // the question, then what it says under it.
            .role(accesskit::Role::AlertDialog)
            .aria_label(shown.question.title.clone())
            .when_some(shown.question.detail.clone(), |this, detail| this.aria_description(detail))
            .on_action(cx.listener(|this, _: &Accept, window, cx| this.press(Key::Enter, window, cx)))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| this.press(Key::Escape, window, cx)))
            .on_action(cx.listener(|this, _: &NextChoice, window, cx| this.press(Key::Next, window, cx)))
            .on_action(cx.listener(|this, _: &PreviousChoice, window, cx| this.press(Key::Previous, window, cx)))
            .child(div().id("confirm-scrim").absolute().inset_0().bg(t.scrim).when(open, |scrim| {
                scrim
                    .occlude()
                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _: &MouseDownEvent, window, cx| this.press(Key::Escape, window, cx)))
                    .on_mouse_down(MouseButton::Right, cx.listener(|this, _: &MouseDownEvent, window, cx| this.press(Key::Escape, window, cx)))
            }))
            .child(div().absolute().inset_0().flex().items_center().justify_center().child(card));
        let overlay = match (open, fade_in.is_zero(), fade_out.is_zero()) {
            (true, false, _) => overlay
                .with_animation(("confirm-fade", self.generation), Animation::new(fade_in).with_easing(ease_out_quint()), |overlay, delta| {
                    overlay.opacity(delta)
                })
                .into_any_element(),
            (false, _, false) => overlay
                .with_animation(("confirm-fade", self.generation), Animation::new(fade_out).with_easing(ease_out_quint()), |overlay, delta| {
                    overlay.opacity(1. - delta)
                })
                .into_any_element(),
            _ => overlay.into_any_element(),
        };
        deferred(overlay).with_priority(PRIORITY).into_any_element()
    }
}

/// The confirmation open over `window`, for the automation's `state`: its
/// title, detail and buttons (label, `default` for Enter's, `cancel` for
/// Esc's, `danger`, and where it is drawn). `null` when none is open.
#[cfg(automation)]
pub fn automation_state(window: &Window, cx: &App) -> Value {
    window
        .root::<Root>()
        .flatten()
        .and_then(|root| root.read(cx).plugin::<ConfirmLayer>())
        .map_or(Value::Null, |layer| layer.read(cx).automation_state())
}

#[cfg(test)]
mod tests {
    use core::prelude::v1::test;

    use super::*;

    fn keep() -> Confirm {
        Confirm::new("1 comment was never sent. Keep anyway?").choice("Keep").cancel("Cancel")
    }

    #[test]
    fn enter_takes_the_cancel_choice_unless_the_question_names_another() {
        assert_eq!(Picker::new(&keep()).press(Key::Enter), Some(1));
        let save = Confirm::new("Save changes to a.rs?").choice("Save").danger("Don't Save").cancel("Cancel").default_choice(0);
        assert_eq!(Picker::new(&save).press(Key::Enter), Some(0));
        // A default past the last button is ignored.
        assert_eq!(Picker::new(&keep().default_choice(5)).press(Key::Enter), Some(1));
    }

    #[test]
    fn escape_cancels_whatever_is_highlighted() {
        let mut picker = Picker::new(&keep());
        picker.press(Key::Next);
        assert_eq!(picker.press(Key::Escape), Some(1));
        let save = Confirm::new("Save?").choice("Save").danger("Don't Save").cancel("Cancel").default_choice(0);
        assert_eq!(Picker::new(&save).press(Key::Escape), Some(2));
    }

    #[test]
    fn without_a_cancel_button_the_last_one_cancels() {
        let question = Confirm::new("Go?").choice("Go").choice("Stay");
        assert_eq!(Picker::new(&question).press(Key::Escape), Some(1));
        assert_eq!(Picker::new(&question).press(Key::Enter), Some(1));
    }

    #[test]
    fn tab_and_the_arrows_move_the_highlight_round() {
        let save = Confirm::new("Save?").choice("Save").danger("Don't Save").cancel("Cancel");
        let mut picker = Picker::new(&save);
        assert_eq!(picker.picked, 2);
        assert_eq!(picker.press(Key::Next), None);
        assert_eq!(picker.picked, 0);
        assert_eq!(picker.press(Key::Previous), None);
        assert_eq!(picker.press(Key::Previous), None);
        assert_eq!(picker.picked, 1);
        assert_eq!(picker.press(Key::Enter), Some(1));
    }

    /// Closing several tabs that each ask waits for one answer before the
    /// next question, which would cancel it.
    #[test]
    fn a_question_tells_when_it_is_answered() {
        use std::cell::Cell;
        let cx = gpui_test::TestAppContext::single();
        let window = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::init(crate::theme::ThemeId::ALL[0], cx);
            init(cx);
            cx.open_window(WindowOptions::default(), |window, cx| {
                let content = cx.new(|_| EmptyView);
                cx.new(|cx| Root::new(content, window, cx))
            })
            .expect("the test platform opens windows")
        });
        let window = AnyWindowHandle::from(window);
        let in_window = |cx: &mut App, f: &dyn Fn(&mut Window, &mut App)| window.update(cx, |_, window, cx| f(window, cx)).unwrap();
        let done = Rc::new(Cell::new(false));
        let first = done.clone();
        cx.update(|cx| {
            in_window(cx, &|window, cx| {
                assert!(Confirm::answered(window, cx).is_none(), "nothing asked yet");
                let _asked = Confirm::new("Save changes to a.rs?").choice("Save").cancel("Cancel").ask(window, cx);
                let answered = Confirm::answered(window, cx).expect("a question is open");
                let first = first.clone();
                cx.spawn(async move |_| {
                    answered.await;
                    first.set(true);
                })
                .detach();
            })
        });
        cx.run_until_parked();
        assert!(!done.get(), "still open");
        cx.update(|cx| {
            in_window(cx, &|window, cx| {
                let layer = window.root::<Root>().flatten().and_then(|root| root.read(cx).plugin::<ConfirmLayer>()).unwrap();
                layer.update(cx, |layer, cx| layer.answer(0, window, cx));
                assert!(Confirm::answered(window, cx).is_none(), "answered");
            })
        });
        cx.run_until_parked();
        assert!(done.get());
    }
}
