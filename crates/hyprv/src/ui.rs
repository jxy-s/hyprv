//! Building blocks shared by every page. Body text is 12px and rows are 26px tall.

use std::time::Duration;

use gpui_kit::{
    component::{h_flex, tooltip::Tooltip},
    prelude::*,
    *,
};
use hyprv_core::model::VirtualMachine;

use crate::theme::{self, BODY};

pub const ROW: Pixels = px(26.);

/// Code points in Segoe MDL2 Assets, which ships with Windows 10 and 11.
pub mod icons {
    pub const DEVICES: char = '\u{E977}';
    pub const VM: char = '\u{E8A9}';
    pub const REMOTE: char = '\u{E8AF}';
    pub const SETTINGS: char = '\u{E713}';
    pub const MENU: char = '\u{E700}';
    pub const INFO: char = '\u{E946}';
    pub const DEBUG: char = '\u{EBE8}';
    pub const ADD: char = '\u{E710}';
    pub const CLOSE: char = '\u{E711}';
    pub const PLAY: char = '\u{E768}';
    pub const REFRESH: char = '\u{E72C}';
    pub const REMOTE_HOST: char = '\u{E968}';
    pub const CAPTION_MINIMIZE: char = '\u{E921}';
    pub const CAPTION_MAXIMIZE: char = '\u{E922}';
    pub const CAPTION_RESTORE: char = '\u{E923}';
    pub const CAPTION_CLOSE: char = '\u{E8BB}';
}

pub fn glyph(icon: char, size: Pixels) -> Div {
    div()
        .flex_shrink_0()
        .font_family("Segoe MDL2 Assets")
        .text_size(size)
        .line_height(size)
        .child(SharedString::from(icon.to_string()))
}

/// The content of a button with an icon in front of its label.
pub fn glyph_label(icon: char, label: impl Into<SharedString>) -> Div {
    h_flex()
        .gap_1p5()
        .child(glyph(icon, px(12.)))
        .child(label.into())
}

/// A selectable list row. Add children, `on_click` and `on_mouse_down`.
pub fn row(id: impl Into<ElementId>, selected: bool, cx: &App) -> Stateful<Div> {
    let p = *theme::palette(cx);
    h_flex()
        .id(id)
        .h(ROW)
        .flex_shrink_0()
        .w_full()
        .px_2()
        .gap_1p5()
        .rounded(px(4.))
        .text_size(BODY)
        .when(selected, |d| d.bg(p.selected))
        .hover(move |d| d.bg(if selected { p.selected } else { p.hover }))
}

/// A heading above a group of rows or fields.
pub fn section_title(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .flex_shrink_0()
        .px_2()
        .pt_2()
        .pb_1()
        .text_size(px(11.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::palette(cx).text_secondary)
        .child(text.into())
}

/// A form line: label on the left in a fixed column, control on the right.
pub fn field(label: impl Into<SharedString>, control: impl IntoElement, cx: &App) -> Div {
    h_flex()
        .min_h(ROW)
        .flex_shrink_0()
        .w_full()
        .gap_2()
        .text_size(BODY)
        .child(
            div()
                .w(px(140.))
                .flex_shrink_0()
                .text_color(theme::palette(cx).text_secondary)
                .child(label.into()),
        )
        .child(div().flex_1().min_w_0().child(control))
}

pub fn text_tooltip(
    text: impl Into<SharedString>,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text = text.into();
    move |window, cx| Tooltip::new(text.clone()).build(window, cx)
}

/// The state dot in front of a VM's name. It pulses while an operation runs: blue for
/// snapshot work, otherwise green for a running VM and amber for any other.
pub fn vm_dot(vm: &VirtualMachine, cx: &App) -> AnyElement {
    let p = theme::palette(cx);
    let busy = vm.is_transitioning() || vm.pending_state_change;
    let color = if busy && !vm.pending_job_label.is_empty() {
        p.job
    } else if vm.is_running() {
        p.running
    } else if busy || vm.is_paused() {
        p.transition
    } else {
        p.off
    };
    let dot = div().size(px(6.)).flex_shrink_0().rounded_full().bg(color);
    if !busy {
        return dot.into_any_element();
    }
    dot.with_animation(
        ElementId::Name(format!("dot-{}", vm.guid).into()),
        Animation::new(Duration::from_millis(1100)).repeat(),
        |dot, t| dot.opacity(0.2 + 0.8 * (2. * t - 1.).abs()),
    )
    .into_any_element()
}

pub fn vm_name(vm: &VirtualMachine) -> &str {
    if vm.element_name.is_empty() {
        "<no name>"
    } else {
        &vm.element_name
    }
}

/// The VM's name, with Hyper-V's job text while there is a job.
pub fn vm_label(vm: &VirtualMachine) -> SharedString {
    if vm.status_text.is_empty() {
        vm_name(vm).to_owned().into()
    } else {
        format!("{} - {}", vm_name(vm), vm.status_text).into()
    }
}

/// Like [`vm_label`], naming the state when there is no job.
pub fn vm_description(vm: &VirtualMachine) -> SharedString {
    match vm.stable_status_label() {
        state if vm.status_text.is_empty() && !state.is_empty() => {
            format!("{} - {state}", vm_name(vm)).into()
        }
        _ => vm_label(vm),
    }
}
