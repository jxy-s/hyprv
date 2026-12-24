//! Modal windows. A dialog is a real top-level window owned by the one it blocks, so it
//! stacks above the guest, whose input is off while a dialog is open.

use std::time::Duration;

use gpui_kit::{
    component::{
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        input::{Input, InputEvent, InputState},
        v_flex,
    },
    prelude::*,
    *,
};

use crate::{
    app::{self, Shell, WindowEntry},
    menus::IconName,
    sign::Sign,
    theme::{self, BODY},
    win,
};

pub use crate::pickers::{pick_file, pick_folder, pick_new_file};

const CONTEXT: &str = "HyprvDialog";
const MESSAGE_WIDTH: Pixels = px(440.);
const LINE: Pixels = px(17.);

actions!(dialog, [Dismiss, Submit]);

/// Open dialogs, outermost first within each window.
#[derive(Default)]
struct Modals {
    open: Vec<Modal>,
    /// Title bar icons by window.
    icons: Vec<(isize, win::Icon)>,
    /// Dialogs GPUI has yet to destroy. Destroying one re-enables its owner, so nothing
    /// new may block that owner before then.
    closing: Vec<isize>,
}
impl Global for Modals {}

#[derive(Clone, Copy)]
struct Modal {
    id: WindowId,
    handle: AnyWindowHandle,
    hwnd: isize,
    owner: isize,
    workspace: isize,
    /// The user may not close it now.
    busy: bool,
}

pub fn init(cx: &mut App) {
    cx.set_global(Modals::default());
    cx.bind_keys([
        KeyBinding::new("escape", Dismiss, Some(CONTEXT)),
        KeyBinding::new("enter", Submit, Some(CONTEXT)),
    ]);
    cx.on_window_closed(|cx, id| release(id, cx)).detach();
}

/// Whether a dialog blocks this workspace window.
pub fn is_blocked(workspace: isize, cx: &App) -> bool {
    cx.global::<Modals>()
        .open
        .iter()
        .any(|m| m.workspace == workspace)
}

/// The workspace window that `id` is, or that it is a dialog of.
pub fn workspace_window(id: WindowId, cx: &App) -> Option<WindowEntry> {
    let hwnd = cx
        .global::<Modals>()
        .open
        .iter()
        .find(|m| m.id == id)
        .map(|m| m.workspace);
    cx.global::<Shell>()
        .windows
        .iter()
        .find(|w| w.handle.window_id() == id || Some(w.hwnd) == hwnd)
        .cloned()
}

/// Opens `build`'s view as a dialog over `window`, on top of any dialog already there.
/// `size` excludes the title bar and shrinks to fit the screen.
pub fn open<V: Render>(
    sign: Sign,
    title: impl Into<SharedString>,
    size: Size<Pixels>,
    window: &Window,
    cx: &mut App,
    build: impl FnOnce(&mut Window, &mut App) -> Entity<V> + 'static,
) {
    open_over(window.window_handle(), sign, title.into(), size, cx, build);
}

fn open_over<V: Render>(
    over: AnyWindowHandle,
    sign: Sign,
    title: SharedString,
    size: Size<Pixels>,
    cx: &mut App,
    build: impl FnOnce(&mut Window, &mut App) -> Entity<V> + 'static,
) {
    let Some(workspace) = workspace_window(over.window_id(), cx) else {
        hyprv_core::log!("[dialog] no window for {title:?}");
        return;
    };
    cx.spawn(async move |cx| {
        while cx.update(|cx| {
            let closing = &mut cx.global_mut::<Modals>().closing;
            closing.retain(|&hwnd| win::exists(hwnd));
            !closing.is_empty()
        }) {
            cx.background_executor()
                .timer(Duration::from_millis(5))
                .await;
        }
        let over = cx.update(|cx| {
            let open = &cx.global::<Modals>().open;
            open.iter()
                .rfind(|m| m.workspace == workspace.hwnd)
                .map_or((workspace.handle, workspace.hwnd), |m| (m.handle, m.hwnd))
        });
        let Ok((bounds, scale)) = over
            .0
            .update(cx, |_, window, _| (window.bounds(), window.scale_factor()))
        else {
            return;
        };
        // GPUI makes the thread's active window the owner, and that is the guest while
        // it has the focus.
        win::set_active(over.1);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(fit(size, bounds, over.1, scale))),
            titlebar: Some(TitlebarOptions {
                title: Some(title),
                ..Default::default()
            }),
            kind: WindowKind::Dialog,
            is_resizable: false,
            is_minimizable: false,
            ..Default::default()
        };
        let opened = cx.update(|cx| {
            gpui_kit::open_window(options, cx, move |window, cx| {
                let modal = Modal {
                    id: window.window_handle().window_id(),
                    handle: window.window_handle(),
                    hwnd: win::hwnd_of(window),
                    owner: over.1,
                    workspace: workspace.hwnd,
                    busy: false,
                };
                if win::owner(modal.hwnd) != modal.owner {
                    win::set_owner(modal.hwnd, modal.owner);
                    win::enable(modal.owner, false);
                }
                cx.global_mut::<Modals>().open.push(modal);
                theme::apply_to_window(window, cx);
                let icon = sign.icon(win::dpi(modal.hwnd), cx);
                win::set_title_icon(modal.hwnd, icon.as_ref());
                if let Some(icon) = icon {
                    cx.global_mut::<Modals>().icons.push((modal.hwnd, icon));
                }
                window.on_window_should_close(cx, |window, cx| {
                    let id = window.window_handle().window_id();
                    let allowed = !is_busy(id, cx);
                    if allowed {
                        release(id, cx);
                    }
                    allowed
                });
                refresh_workspace(modal.workspace, cx);
                build(window, cx)
            })
        });
        if let Err(e) = opened.await {
            hyprv_core::log!("[dialog] {e:#}");
        }
    })
    .detach();
}

/// Centers the dialog over its owner, inside the work area.
fn fit(size: Size<Pixels>, over: Bounds<Pixels>, owner: isize, scale: f32) -> Bounds<Pixels> {
    let margin = px(16.);
    // GPUI takes the outer size.
    let (frame_width, frame_height) = win::dialog_frame(owner);
    let mut size = size
        + gpui_kit::size(
            px(frame_width as f32 / scale),
            px(frame_height as f32 / scale),
        );
    let area = win::work_area(owner).map(|r| {
        let logical = |v: i32| px(v as f32 / scale);
        Bounds::new(
            point(logical(r.x), logical(r.y)),
            gpui_kit::size(logical(r.w), logical(r.h)),
        )
    });
    if let Some(area) = area {
        size.width = size.width.min(area.size.width - margin);
        size.height = size.height.min(area.size.height - margin);
    }
    let mut at = over.center() - point(size.width / 2., size.height / 2.);
    if let Some(area) = area {
        at.x = at.x.min(area.right() - size.width).max(area.left());
        at.y = at.y.min(area.bottom() - size.height).max(area.top());
    }
    Bounds::new(at, size)
}

/// Closes a dialog. NEVER use `Window::remove_window` for one: Windows would activate
/// some other application while the owner is still disabled.
pub fn close(window: &mut Window, cx: &mut App) {
    release(window.window_handle().window_id(), cx);
    window.remove_window();
}

/// While busy, Escape, Alt+F4 and the title bar don't close the dialog. [`close`] still
/// does.
pub fn set_busy(busy: bool, window: &mut Window, cx: &mut App) {
    let id = window.window_handle().window_id();
    let modals = &mut cx.global_mut::<Modals>().open;
    if let Some(modal) = modals.iter_mut().find(|m| m.id == id) {
        modal.busy = busy;
    }
}

fn is_busy(id: WindowId, cx: &App) -> bool {
    let modals = &cx.global::<Modals>().open;
    modals.iter().any(|m| m.id == id && m.busy)
}

fn release(id: WindowId, cx: &mut App) {
    let modals = cx.global_mut::<Modals>();
    let Some(at) = modals.open.iter().position(|m| m.id == id) else {
        return;
    };
    let modal = modals.open.remove(at);
    modals.closing.push(modal.hwnd);
    win::enable(modal.owner, true);
    // The guest gets its focus back once Windows is done activating the owner.
    cx.spawn(async move |cx| {
        while win::exists(modal.hwnd) {
            cx.background_executor()
                .timer(Duration::from_millis(5))
                .await;
        }
        cx.update(|cx| {
            let icons = &mut cx.global_mut::<Modals>().icons;
            icons.retain(|(hwnd, _)| *hwnd != modal.hwnd);
            let entry = cx
                .global::<Shell>()
                .windows
                .iter()
                .find(|w| w.hwnd == modal.workspace);
            if let Some(workspace) = entry.map(|w| w.workspace.clone()) {
                _ = workspace.update(cx, |ws, cx| {
                    ws.place_sessions(cx);
                    ws.focus_session(cx);
                });
            }
        });
    })
    .detach();
}

fn refresh_workspace(hwnd: isize, cx: &mut App) {
    // Deferred: the caller may be inside that very window's update.
    cx.defer(move |cx| {
        let entry = cx.global::<Shell>().windows.iter().find(|w| w.hwnd == hwnd);
        if let Some(workspace) = entry.map(|w| w.workspace.clone()) {
            _ = workspace.update(cx, |ws, cx| ws.place_sessions(cx));
        }
    });
}

/// Shows a message with an OK button over `window`.
pub fn error(
    title: impl Into<SharedString>,
    message: impl Into<SharedString>,
    window: &Window,
    cx: &mut App,
) {
    error_over(window.window_handle(), title, message, cx);
}

/// Like [`error`], for code that outlived its window: without it the front window is used.
pub fn error_over(
    window: AnyWindowHandle,
    title: impl Into<SharedString>,
    message: impl Into<SharedString>,
    cx: &mut App,
) {
    notice_over(Sign::Error, window, title, message, cx);
}

/// Like [`error_over`], for what may not be an error.
pub fn notice_over(
    sign: Sign,
    window: AnyWindowHandle,
    title: impl Into<SharedString>,
    message: impl Into<SharedString>,
    cx: &mut App,
) {
    let window = match workspace_window(window.window_id(), cx) {
        Some(_) => window,
        None => match app::front_window(cx) {
            Some(front) => front.handle,
            None => return,
        },
    };
    show_message(
        Message {
            sign,
            title: title.into(),
            body: message.into(),
            accept: None,
            checkbox: None,
            input: None,
        },
        window,
        cx,
        |_, _, _| {},
    );
}

/// A question asked before an action, unless the user turned it off in the settings.
pub struct Confirm {
    /// The settings key of this question.
    pub key: &'static str,
    /// A warning if the action loses anything, else the action's icon in the menu.
    pub sign: Sign,
    pub title: SharedString,
    pub body: SharedString,
    /// Names the action on its button.
    pub accept: SharedString,
    /// An option and its default, which also applies when the question is turned off.
    pub checkbox: Option<(SharedString, bool)>,
}

/// Runs `action` once the user agrees, with the state of the checkbox. EVERY destructive
/// action goes through here.
pub fn confirm_and_act(
    confirm: Confirm,
    window: &mut Window,
    cx: &mut App,
    action: impl FnOnce(bool, &mut Window, &mut App) + 'static,
) {
    let default = confirm.checkbox.as_ref().is_some_and(|c| c.1);
    if !app::settings(cx).confirmation_enabled(confirm.key) {
        hyprv_core::log!("[confirm] {} is turned off", confirm.key);
        return action(default, window, cx);
    }
    let owner = window.window_handle();
    show_message(
        Message {
            sign: confirm.sign,
            title: confirm.title,
            body: confirm.body,
            accept: Some(confirm.accept),
            checkbox: confirm.checkbox,
            input: None,
        },
        owner,
        cx,
        move |answer, _, cx| {
            let checked = answer.checked;
            cx.defer(move |cx| {
                if let Err(e) = owner.update(cx, |_, window, cx| action(checked, window, cx)) {
                    hyprv_core::log!("[confirm] {e:#}");
                }
            });
        },
    );
}

/// Asks for one line of text. `accept` gets it trimmed, and only if it isn't empty.
pub fn prompt(
    title: impl Into<SharedString>,
    label: impl Into<SharedString>,
    initial: impl Into<SharedString>,
    button: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
    accept: impl FnOnce(String, &mut Window, &mut App) + 'static,
) {
    let owner = window.window_handle();
    show_message(
        Message {
            sign: Sign::About(IconName::Pencil),
            title: title.into(),
            body: label.into(),
            accept: Some(button.into()),
            checkbox: None,
            input: Some(initial.into()),
        },
        owner,
        cx,
        move |answer, _, cx| {
            let text = answer.text.trim().to_owned();
            if text.is_empty() {
                return;
            }
            cx.defer(move |cx| {
                if let Err(e) = owner.update(cx, |_, window, cx| accept(text, window, cx)) {
                    hyprv_core::log!("[prompt] {e:#}");
                }
            });
        },
    );
}

struct Message {
    sign: Sign,
    title: SharedString,
    body: SharedString,
    /// Without it the only button is OK.
    accept: Option<SharedString>,
    checkbox: Option<(SharedString, bool)>,
    input: Option<SharedString>,
}

struct Answer {
    checked: bool,
    text: SharedString,
}

type OnAccept = Box<dyn FnOnce(Answer, &mut Window, &mut App)>;

fn show_message(
    message: Message,
    over: AnyWindowHandle,
    cx: &mut App,
    on_accept: impl FnOnce(Answer, &mut Window, &mut App) + 'static,
) {
    let inner = MESSAGE_WIDTH - px(32.);
    let font = gpui_kit::font(cx.global::<component::Theme>().font_family.clone());
    let mut wrapper = cx.text_system().line_wrapper(font, BODY);
    let lines: usize = message
        .body
        .lines()
        .map(|line| {
            1 + wrapper
                .wrap_line(
                    &[LineFragment::text(line)],
                    inner,
                    IndentAdjustment::NoIndent,
                )
                .count()
        })
        .sum();
    drop(wrapper);
    let mut height = px(82.) + LINE * lines as f32;
    if message.checkbox.is_some() || message.input.is_some() {
        height += px(40.);
    }
    let (sign, title) = (message.sign, message.title.clone());
    open_over(
        over,
        sign,
        title,
        size(MESSAGE_WIDTH, height),
        cx,
        move |window, cx| cx.new(|cx| MessageDialog::new(message, Box::new(on_accept), window, cx)),
    );
}

struct MessageDialog {
    message: Message,
    checked: bool,
    input: Option<Entity<InputState>>,
    on_accept: Option<OnAccept>,
    focus: FocusHandle,
}

impl MessageDialog {
    fn new(
        message: Message,
        on_accept: OnAccept,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let input = message.input.clone().map(|text| {
            cx.new(|cx| {
                let input = InputState::new(window, cx).default_value(text);
                input.focus(window, cx);
                input
            })
        });
        match &input {
            Some(input) => {
                cx.subscribe_in(input, window, |this, _, event, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.accept(window, cx);
                    }
                })
                .detach();
                // Selected, so typing replaces it.
                let input = input.clone();
                window.defer(cx, move |window, cx| {
                    input.update(cx, |input, cx| input.select_all(window, cx));
                });
            }
            None => focus.focus(window, cx),
        }
        Self {
            checked: message.checkbox.as_ref().is_some_and(|c| c.1),
            message,
            input,
            on_accept: Some(on_accept),
            focus,
        }
    }

    fn accept(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let answer = Answer {
            checked: self.checked,
            text: self
                .input
                .as_ref()
                .map(|input| input.read(cx).value())
                .unwrap_or_default(),
        };
        if let Some(on_accept) = self.on_accept.take() {
            on_accept(answer, window, cx);
        }
        close(window, cx);
    }

    /// Enter accepts typed text, but never a question: that takes a deliberate click.
    fn submit(&mut self, _: &Submit, window: &mut Window, cx: &mut Context<Self>) {
        if self.focus.is_focused(window) {
            close(window, cx);
        } else {
            // The focused button takes the key.
            cx.propagate();
        }
    }
}

impl Render for MessageDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let asks_text = self.input.is_some();
        let checkbox = self.message.checkbox.as_ref().map(|(label, _)| {
            Checkbox::new("option")
                .label(label.clone())
                .checked(self.checked)
                .on_change(cx.listener(|this, checked, _, cx| {
                    this.checked = *checked;
                    cx.notify();
                }))
        });
        let accept = self.message.accept.clone().map(|label| {
            Button::new("accept")
                .label(label)
                .map(|b| if asks_text { b.primary() } else { b })
                .on_click(cx.listener(|this, _, window, cx| this.accept(window, cx)))
        });
        let dismiss = match accept {
            Some(_) => "Cancel",
            None => "OK",
        };
        frame(
            v_flex()
                .gap_3()
                .child(div().line_height(LINE).child(self.message.body.clone()))
                .children(checkbox)
                .children(self.input.as_ref().map(Input::new)),
            [
                accept.map(IntoElement::into_any_element),
                Some(
                    Button::new("dismiss")
                        .label(dismiss)
                        .map(|b| if asks_text { b } else { b.primary() })
                        .on_click(|_, window, cx| close(window, cx))
                        .into_any_element(),
                ),
            ]
            .into_iter()
            .flatten(),
            cx,
        )
        .track_focus(&self.focus)
        .on_action(cx.listener(Self::submit))
    }
}

/// The standard dialog layout: scrolling content above a row of buttons. Escape closes
/// it; add `.on_action` for [`Submit`] to handle Enter.
pub fn frame(
    content: impl IntoElement,
    buttons: impl IntoIterator<Item = AnyElement>,
    cx: &App,
) -> Div {
    let p = theme::palette(cx);
    v_flex()
        .key_context(CONTEXT)
        .on_action(|_: &Dismiss, window, cx| {
            if !is_busy(window.window_handle().window_id(), cx) {
                close(window, cx);
            }
        })
        .size_full()
        .bg(p.dialog)
        .text_size(BODY)
        .child(
            div()
                .id("dialog-content")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .p_4()
                .child(content),
        )
        .child(
            h_flex()
                .flex_shrink_0()
                .justify_end()
                .gap_2()
                .p_3()
                .border_t_1()
                .border_color(p.divider)
                .children(buttons),
        )
}
