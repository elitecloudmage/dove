//! The pieces the projects' screens and dialogs share (the first launch,
//! the start screen, Clone from GitHub, New project): the dialog card with
//! its head, body and foot, the three button looks, a field's frame, the
//! progress bar, toasts, and Dove's and GitHub's marks.

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::theme::{Tokens, with_alpha};

/// GitHub's and Discord's marks.
pub const GITHUB_MARK: &str = "icons/brand/github.svg";
pub const DISCORD_MARK: &str = "icons/brand/discord.svg";
/// The star of a pinned project.
pub const STAR: &str = "icons/brand/star.svg";

/// An svg mark at `size`.
pub fn mark(path: &'static str, size: f32, color: Hsla) -> Svg {
    svg().path(path).flex_none().size(px(size)).text_color(color)
}

/// A square tile with an icon or mark in it ("Open a folder" 34px blue).
pub fn tile(size: f32, radius: f32, bg: Hsla, child: impl IntoElement) -> Div {
    div().flex().flex_none().items_center().justify_center().size(px(size)).rounded(px(radius)).bg(bg).child(child)
}

/// The blue button that moves on ("Continue", "Clone", "Create").
pub fn blue_btn(id: impl Into<ElementId>, label: impl Into<SharedString>, icon: Option<IconName>, t: &Tokens) -> Stateful<Div> {
    filled(id, label, icon, t.blue, gpui_kit::white())
}

/// The light filled button ("Open", "Switch to it", "Close dove").
pub fn light_btn(id: impl Into<ElementId>, label: impl Into<SharedString>, icon: Option<IconName>, t: &Tokens) -> Stateful<Div> {
    filled(id, label, icon, t.text, t.chrome_bg)
}

fn filled(id: impl Into<ElementId>, label: impl Into<SharedString>, icon: Option<IconName>, bg: Hsla, ink: Hsla) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(px(5.))
        .py(px(3.))
        .px(px(9.))
        .rounded(px(6.))
        .bg(bg)
        .cursor_pointer()
        .hover(|this| this.opacity(0.9))
        .text_size(px(12.))
        .line_height(px(15.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(ink)
        .whitespace_nowrap()
        .when_some(icon, |this, icon| this.child(Icon::new(icon).size(px(13.)).text_color(ink)))
        .child(label.into())
}

/// The hairline button ("Cancel", "Back", "New window").
pub fn outline_btn(id: impl Into<ElementId>, label: impl Into<SharedString>, icon: Option<IconName>, t: &Tokens) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(px(5.))
        .py(px(3.))
        .px(px(10.))
        .rounded(px(6.))
        .border_1()
        .border_color(t.veil(0x24))
        .cursor_pointer()
        .hover(|this| this.bg(t.veil(0x0a)))
        .text_size(px(12.))
        .line_height(px(15.))
        .text_color(t.text)
        .whitespace_nowrap()
        .when_some(icon, |this, icon| this.child(Icon::new(icon).size(px(13.)).text_color(t.text)))
        .child(label.into())
}

/// A key chip ("Ctrl O"): one plain mono label.
pub fn kbd(keys: impl Into<SharedString>, t: &Tokens) -> Div {
    div()
        .flex_none()
        .px(px(6.))
        .py(px(1.))
        .rounded(px(4.))
        .bg(t.veil(0x12))
        .font_family(t.mono_font.clone())
        .text_size(px(10.5))
        .line_height(px(14.))
        .text_color(t.text_muted)
        .child(keys.into())
}

/// A field's frame: 32 tall, the input colour, blue while focused, red
/// while what it holds is refused.
pub fn field_frame(focused: bool, error: bool, t: &Tokens) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(7.))
        .h(px(32.))
        .px(px(10.))
        .rounded(px(7.))
        .bg(t.input_bg)
        .map(|this| match (error, focused) {
            (true, _) => this.border(px(1.5)).border_color(t.red),
            (false, true) => this.border(px(1.5)).border_color(t.blue),
            _ => this.border_1().border_color(t.veil(0x1a)),
        })
}

/// A field's label above it ("Link", "Save to").
pub fn field_label(text: impl Into<SharedString>, t: &Tokens) -> Div {
    div().text_size(px(12.)).line_height(px(15.)).font_weight(FontWeight::MEDIUM).text_color(t.text_secondary).child(text.into())
}

/// A 4px progress bar, `fraction` full.
pub fn progress_bar(fraction: f32, t: &Tokens) -> Div {
    div()
        .relative()
        .w_full()
        .h(px(4.))
        .rounded(px(2.))
        .bg(t.veil(0x1a))
        .child(div().absolute().left_0().top_0().bottom_0().w(relative(fraction.clamp(0., 1.))).rounded(px(2.)).bg(t.blue))
}

/// A dialog's card, `width` wide.
pub fn card(id: impl Into<ElementId>, width: f32, t: &Tokens) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_col()
        .w(px(width))
        .rounded(px(14.))
        .bg(t.raised_bg)
        .border_1()
        .border_color(t.veil(0x1f))
        .shadow(vec![t.drop_shadow(20., 50., 0xc0)])
        .overflow_hidden()
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

/// A dialog's head: its icon, title and × (52 tall, a hairline under it).
pub fn head(icon: Option<AnyElement>, title: impl Into<SharedString>, on_close: impl Fn(&mut Window, &mut App) + 'static, t: &Tokens) -> Div {
    head_with(icon, title, None, on_close, t)
}

/// [`head`] with a tag after the title ("found VS Code and Cursor").
pub fn head_with(icon: Option<AnyElement>, title: impl Into<SharedString>, tag: Option<AnyElement>, on_close: impl Fn(&mut Window, &mut App) + 'static, t: &Tokens) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(10.))
        .h(px(52.))
        .pl(px(18.))
        .pr(px(14.))
        .border_b_1()
        .border_color(t.veil(0x0f))
        .children(icon)
        .child(div().min_w_0().truncate().text_size(px(15.)).line_height(px(18.)).font_weight(FontWeight::SEMIBOLD).text_color(t.text).child(title.into()))
        .children(tag)
        .child(div().flex_1())
        .child(
            div()
                .id("dialog-close")
                .role(accesskit::Role::Button)
                .aria_label("Close")
                .flex_none()
                .cursor_pointer()
                .rounded(px(5.))
                .hover(|this| this.bg(t.veil(0x0f)))
                .on_click(move |_, window, cx| on_close(window, cx))
                .child(Icon::new(IconName::X).size(px(16.)).text_color(t.text_muted)),
        )
}

/// A dialog's body: 18 / 20 / 20 padding, 16 between parts.
pub fn body() -> Div {
    div().flex().flex_col().gap(px(16.)).pt(px(18.)).px(px(20.)).pb(px(20.))
}

/// A dialog's foot: a hairline over it, its note on the left and its
/// buttons on the right.
pub fn foot(t: &Tokens) -> Div {
    div().flex().flex_none().items_center().gap(px(8.)).pt(px(12.)).pb(px(12.)).pl(px(20.)).pr(px(16.)).border_t_1().border_color(t.veil(0x12))
}

/// A foot's note ("Opens when done").
pub fn foot_note(text: impl Into<SharedString>, t: &Tokens) -> Div {
    div().flex_1().min_w_0().truncate().text_size(px(11.5)).line_height(px(14.)).text_color(t.text_muted).child(text.into())
}

/// A small note under a field or in a dialog: an icon and grey words.
pub fn note(icon: IconName, icon_color: Hsla, text: impl Into<SharedString>, t: &Tokens) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(7.))
        .child(Icon::new(icon).size(px(14.)).text_color(icon_color))
        .child(div().text_size(px(12.)).line_height(px(15.)).text_color(t.text_muted).child(text.into()))
}

/// The dimmed layer a dialog sits on, over the window's content (between
/// the top bar and the status bar); a click on it runs `on_dismiss`.
pub fn scrim(id: impl Into<ElementId>, dialog: impl IntoElement, on_dismiss: impl Fn(&mut Window, &mut App) + 'static) -> Stateful<Div> {
    div()
        .id(id)
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(gpui_kit::black().opacity(0.45))
        .occlude()
        .on_mouse_down(MouseButton::Left, move |_, window, cx| on_dismiss(window, cx))
        .child(dialog)
}

/// A toast at the bottom of the window: an icon, what happened, and its
/// buttons.
pub fn toast(id: impl Into<ElementId>, icon: IconName, icon_color: Hsla, text: impl Into<SharedString>, detail: Option<SharedString>, t: &Tokens) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(px(10.))
        .pt(px(9.))
        .pb(px(9.))
        .pl(px(14.))
        .pr(px(10.))
        .rounded(px(10.))
        .bg(t.tooltip_bg)
        .border_1()
        .border_color(t.veil(0x1f))
        .shadow(vec![t.drop_shadow(10., 28., 0x90)])
        .occlude()
        .child(Icon::new(icon).size(px(15.)).text_color(icon_color))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .min_w_0()
                .child(div().text_size(px(12.5)).line_height(px(15.)).text_color(t.text).child(text.into()))
                .when_some(detail, |this, detail| this.child(div().text_size(px(11.5)).line_height(px(14.)).text_color(t.text_muted).child(detail))),
        )
}

/// A box of a colour's tint with its stroke ("Found OPENAI_API_KEY", an
/// error, the offline banner).
pub fn tinted(hue: Hsla, radius: f32) -> Div {
    div().flex().rounded(px(radius)).bg(with_alpha(hue, 0x14)).border_1().border_color(with_alpha(hue, 0x4d))
}
