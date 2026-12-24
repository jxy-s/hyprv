//! A window: title bar with tabs, the side panels, and the active tab's content. The
//! free functions are how the rest of the program opens things.

use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};

use anyhow::{Context as _, Result};
use gpui_kit::{
    component::{ActiveTheme as _, h_flex, v_flex},
    prelude::*,
    *,
};
use hyprv_core::{
    rdp::Rect,
    settings::{RecentKind, Window as Geometry},
};

use crate::{
    app::{self, Shell, WindowEntry},
    app_settings::AppSettings,
    dialogs,
    drag_ghost::Ghost,
    flyout::Flyout,
    menus::{self, IconName},
    new_vm::NewVm,
    rail::Rail,
    remote_host_dialog::RemoteHostDialog,
    remote_tab::RemoteTab,
    session::Host,
    sign::Sign,
    tabs::Tab,
    theme::{self, BODY},
    ui::{glyph, icons, text_tooltip},
    vm_settings::VmSettings,
    vm_tab::VmTab,
    welcome::Welcome,
    win,
};

const CONTEXT: &str = "HyprvWorkspace";
const STRIP: Pixels = px(32.);
const BUTTON: Pixels = px(46.);
const SPLITTER: Pixels = px(6.);
const RAIL_WIDTH: (f32, f32) = (120., 480.);
const FLYOUT_WIDTH: (f32, f32) = (200., 600.);
const MIN_SIZE: Size<Pixels> = Size {
    width: px(480.),
    height: px(320.),
};

actions!(workspace, [NextTab, PreviousTab, CloseTab]);

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-tab", NextTab, Some(CONTEXT)),
        KeyBinding::new("ctrl-shift-tab", PreviousTab, Some(CONTEXT)),
        KeyBinding::new("ctrl-f4", CloseTab, Some(CONTEXT)),
    ]);
    // GPUI has no key that cancels a drag.
    cx.intercept_keystrokes(|event, window, cx| {
        if event.keystroke.key == "escape" && cx.has_active_drag() {
            cx.stop_active_drag(window);
            cx.stop_propagation();
        }
    })
    .detach();
    cx.on_window_closed(|cx, id| {
        cx.global_mut::<Shell>()
            .windows
            .retain(|w| w.handle.window_id() != id);
    })
    .detach();
}

/// The tab being dragged. GPUI keeps a drag inside its window, so that window decides on
/// release where the tab goes.
#[derive(Default)]
struct DraggedTab(Option<EntityId>, Weak<Ghost>);
impl Global for DraggedTab {}

/// What GPUI drags. It draws nothing, and takes the ghost with it when the drag ends.
struct DragView(#[expect(dead_code)] Option<Rc<Ghost>>);
impl Render for DragView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Side {
    Rail,
    Flyout,
}

struct Resize {
    side: Side,
    start: Pixels,
    width: f32,
}

struct Panel {
    open: bool,
    width: f32,
}

pub struct Workspace {
    hwnd: isize,
    /// Only the first window is saved and restored; the settings hold one layout.
    primary: bool,
    tabs: Vec<Tab>,
    active: usize,
    rail: Entity<Rail>,
    flyout: Entity<Flyout>,
    rail_panel: Panel,
    flyout_panel: Panel,
    resize: Option<Resize>,
    /// The saved layout is in place, so changes from here on are the user's.
    settled: bool,
    content: Option<Bounds<Pixels>>,
    tab_bounds: Rc<RefCell<Vec<Bounds<Pixels>>>>,
    tab_scroll: ScrollHandle,
    /// Where a dragged tab would land in this strip.
    drop_at: Option<usize>,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    fn new(primary: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let hwnd = win::hwnd_of(window);
        let entry = WindowEntry {
            hwnd,
            handle: window.window_handle(),
            workspace: cx.weak_entity(),
        };
        cx.global_mut::<Shell>().windows.push(entry);
        win::pin_backdrop_active(hwnd);
        theme::apply_to_window(window, cx);

        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let vms = app::vm_feed(cx);
        let settings = app::settings_feed(cx);
        let subscriptions = vec![
            cx.observe_window_bounds(window, |this, _, cx| {
                this.place_sessions(cx);
                this.save_geometry(cx);
            }),
            cx.observe_window_appearance(window, |_, _, cx| cx.defer(theme::apply)),
            cx.observe_in(&vms, window, |this, _, window, cx| {
                this.close_deleted_vms(window, cx);
                cx.notify();
            }),
            cx.observe(&settings, |_, _, cx| cx.notify()),
            // The focused element went away with its panel or tab; without a focus the
            // tab shortcuts would stop working.
            cx.on_focus_lost(window, |this, window, cx| this.focus.focus(window, cx)),
        ];
        let saved = app::settings(cx).window_geometry();
        Self {
            hwnd,
            primary,
            tabs: Vec::new(),
            active: 0,
            rail: cx.new(|cx| Rail::new(window, cx)),
            flyout: cx.new(|cx| Flyout::new(window, cx)),
            rail_panel: Panel {
                open: !primary || saved.rail_visible,
                width: clamp(saved.rail_width as f32, RAIL_WIDTH),
            },
            flyout_panel: Panel {
                open: primary && saved.flyout_visible,
                width: clamp(saved.flyout_width as f32, FLYOUT_WIDTH),
            },
            resize: None,
            settled: false,
            content: None,
            tab_bounds: Rc::default(),
            tab_scroll: ScrollHandle::new(),
            drop_at: None,
            focus,
            _subscriptions: subscriptions,
        }
    }

    fn active_tab(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    fn position(&self, tab: EntityId) -> Option<usize> {
        self.tabs.iter().position(|t| t.id() == tab)
    }

    // Tabs

    fn activate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.is_empty() {
            return;
        }
        self.active = index.min(self.tabs.len() - 1);
        self.tab_scroll.scroll_to_item(self.active);
        self.place_sessions(cx);
        if let Some(tab) = self.active_tab().cloned() {
            tab.on_activated(window, cx);
            let vm = tab.vm_guid(cx);
            self.rail.update(cx, |rail, cx| rail.set_active(vm, cx));
        }
        self.follow_active(cx);
        self.save_tabs(cx);
        cx.notify();
    }

    fn insert(&mut self, tab: Tab, at: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let at = at.map_or(self.tabs.len(), |at| at.min(self.tabs.len()));
        self.tabs.insert(at, tab);
        self.activate(at, window, cx);
    }

    fn take(&mut self, index: usize) -> Tab {
        let tab = self.tabs.remove(index);
        if index < self.active || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
        tab
    }

    fn open_welcome(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let page = cx.new(|cx| Welcome::new(window, cx));
        self.insert(Tab::Welcome(page), None, window, cx);
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.tabs.iter().position(|t| matches!(t, Tab::Settings(_))) {
            Some(open) => self.activate(open, window, cx),
            None => {
                let page = cx.new(|cx| AppSettings::new(window, cx));
                self.insert(Tab::Settings(page), None, window, cx);
            }
        }
    }

    fn close_tab(&mut self, tab: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.position(tab) else {
            return;
        };
        let was_active = index == self.active;
        let closed = self.take(index);
        hyprv_core::log!("[window] closed tab {}", closed.title(cx));
        if !self.tabs.is_empty() {
            if was_active {
                self.activate(self.active, window, cx);
            } else {
                self.save_tabs(cx);
                cx.notify();
            }
        } else if closed.is_session() {
            self.open_welcome(window, cx);
        } else {
            window.remove_window();
        }
    }

    fn close_deleted_vms(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let vms = app::vms(cx).clone();
        // Before the first poll a VM is merely unknown.
        if !vms.has_first_snapshot() {
            return;
        }
        let all = vms.all();
        let gone: Vec<_> = self
            .tabs
            .iter()
            .filter(|tab| {
                tab.vm_guid(cx)
                    .is_some_and(|guid| !all.iter().any(|vm| vm.guid.eq_ignore_ascii_case(&guid)))
            })
            .map(Tab::id)
            .collect();
        for tab in gone {
            self.close_tab(tab, window, cx);
        }
    }

    fn save_tabs(&self, cx: &App) {
        if self.primary && self.settled && !self.tabs.is_empty() {
            let tabs: Vec<_> = self.tabs.iter().map(|tab| tab.saved(cx)).collect();
            app::settings(cx).set_open_tabs(&tabs, Some(self.active));
        }
    }

    fn restore_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let settings = app::settings(cx).clone();
        let saved = if settings.restore_open_tabs() {
            settings.open_tabs()
        } else {
            Vec::new()
        };
        let selected = settings.selected_tab_index();
        let mut active = 0;
        for (i, saved) in saved.into_iter().enumerate() {
            let kind = saved.kind.to_ascii_lowercase();
            let tab = match kind.as_str() {
                "welcome" => Tab::Welcome(cx.new(|cx| Welcome::new(window, cx))),
                "settings" => Tab::Settings(cx.new(|cx| AppSettings::new(window, cx))),
                // Kept even though the VM is unknown: the first poll hasn't finished.
                "vm" => Tab::Vm(cx.new(|cx| VmTab::new(saved.identifier, cx))),
                "rdp" if settings.find_remote_host(&saved.identifier).is_some() => {
                    Tab::Remote(cx.new(|cx| RemoteTab::new(saved.identifier, false, cx)))
                }
                _ => continue,
            };
            if selected == Some(i) {
                active = self.tabs.len();
            }
            self.tabs.push(tab);
        }
        hyprv_core::log!("[window] restored {} tabs", self.tabs.len());
        if self.tabs.is_empty() {
            self.open_welcome(window, cx);
        } else {
            self.activate(active, window, cx);
        }
    }

    // Sessions

    /// Puts every session's popup where this window wants it.
    pub fn place_sessions(&self, cx: &mut App) {
        let Some(content) = self.content else { return };
        let dpi = win::dpi(self.hwnd);
        let scale = dpi as f32 / 96.;
        let physical = |p: Pixels| (f32::from(p) * scale).round() as i32;
        let (left, top) = (physical(content.left()), physical(content.top()));
        let (w, h) = (
            physical(content.right()) - left,
            physical(content.bottom()) - top,
        );
        if w <= 0 || h <= 0 {
            return;
        }
        let (x, y) = win::client_to_screen(self.hwnd, left, top);
        let host = Host {
            hwnd: self.hwnd,
            area: Rect { x, y, w, h },
            dpi,
        };
        let modal = dialogs::is_blocked(self.hwnd, cx);
        // The outgoing session hides before the incoming one shows.
        for (i, tab) in self.tabs.iter().enumerate() {
            if i != self.active {
                tab.place(host, false, modal, cx);
            }
        }
        if let Some(tab) = self.active_tab() {
            tab.place(host, true, modal, cx);
        }
    }

    pub fn focus_session(&self, cx: &mut App) {
        if let Some(tab) = self.active_tab() {
            tab.focus_guest(cx);
        }
    }

    // Panels and geometry

    fn follow_active(&self, cx: &mut Context<Self>) {
        if self.flyout_panel.open {
            let vm = self.active_tab().and_then(|tab| tab.info_vm(cx));
            self.flyout.update(cx, |flyout, cx| flyout.set_vm(vm, cx));
        }
    }

    fn toggle(&mut self, side: Side, cx: &mut Context<Self>) {
        let panel = self.panel(side);
        panel.open = !panel.open;
        self.follow_active(cx);
        self.save_geometry(cx);
        cx.notify();
    }

    fn panel(&mut self, side: Side) -> &mut Panel {
        match side {
            Side::Rail => &mut self.rail_panel,
            Side::Flyout => &mut self.flyout_panel,
        }
    }

    fn drag_splitter(&mut self, position: Pixels, cx: &mut Context<Self>) {
        let Some(Resize { side, start, width }) = self.resize else {
            return;
        };
        let moved = f32::from(position - start);
        self.panel(side).width = match side {
            Side::Rail => clamp(width + moved, RAIL_WIDTH),
            Side::Flyout => clamp(width - moved, FLYOUT_WIDTH),
        };
        cx.notify();
    }

    fn save_geometry(&self, cx: &App) {
        if !self.primary || !self.settled {
            return;
        }
        let settings = app::settings(cx);
        let mut geometry = Geometry {
            rail_visible: self.rail_panel.open,
            rail_width: self.rail_panel.width.into(),
            flyout_visible: self.flyout_panel.open,
            flyout_width: self.flyout_panel.width.into(),
            ..settings.window_geometry()
        };
        if let Some(rect) = win::window_rect(self.hwnd) {
            geometry.position = Some((rect.x, rect.y));
            geometry.width = rect.w;
            geometry.height = rect.h;
        }
        settings.set_window_geometry(&geometry);
    }

    fn debugger_vm(&self, cx: &App) -> Option<String> {
        let guid = self.active_tab()?.vm_guid(cx)?;
        (!app::settings(cx).vm_debugger_args(&guid).is_empty()).then_some(guid)
    }

    // Tab dragging

    /// The strip position for a tab dropped at `x`.
    fn slot_at(&self, x: Pixels) -> usize {
        let bounds = self.tab_bounds.borrow();
        bounds.iter().take_while(|b| b.center().x < x).count()
    }

    fn drag_over(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let at = (px(0.)..STRIP)
            .contains(&position.y)
            .then(|| self.slot_at(position.x));
        if self.drop_at != at {
            self.drop_at = at;
            cx.notify();
        }
    }

    fn move_ghost(&self, position: Point<Pixels>, scale: f32, cx: &App) {
        let ghost = cx.try_global::<DraggedTab>().and_then(|d| d.1.upgrade());
        if let Some(ghost) = ghost {
            let (x, y) = to_screen(self.hwnd, position, scale);
            ghost.follow(x, y);
        }
    }

    fn reorder(&mut self, from: usize, slot: usize, window: &mut Window, cx: &mut Context<Self>) {
        let to = if slot > from { slot - 1 } else { slot };
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.activate(to, window, cx);
    }

    // Rendering

    fn render_tab(&self, index: usize, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let p = *theme::palette(cx);
        let accent = cx.theme().primary;
        let tab = &self.tabs[index];
        let id = tab.id();
        let title = tab.title(cx);
        let active = index == self.active;
        let group = SharedString::from(format!("tab-{id}"));
        let (ghost_title, icon) = (title.clone(), tab.icon());
        let mark = |at: usize| self.drop_at == Some(at) && cx.has_active_drag();
        h_flex()
            .id(("tab", id.as_u64()))
            .role(Role::Tab)
            .aria_label(title.clone())
            .aria_selected(active)
            .tooltip(text_tooltip(title.clone()))
            .group(group.clone())
            .occlude()
            .relative()
            .flex_shrink_0()
            .h_full()
            .max_w(px(240.))
            .pl_2()
            .pr_1()
            .gap_1p5()
            .when(!active, |d| d.text_color(p.text_secondary))
            .hover(move |d| if active { d } else { d.bg(p.hover) })
            .child(glyph(tab.icon(), px(12.)))
            .child(div().min_w_0().truncate().child(title))
            .child(
                h_flex()
                    .id("close")
                    .size(px(20.))
                    .justify_center()
                    .invisible()
                    .group_hover(group, |d| d.visible())
                    .hover(move |d| d.bg(p.hover))
                    .child(glyph(icons::CLOSE, px(8.)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.close_tab(id, window, cx);
                    })),
            )
            .when(active, |d| {
                d.child(
                    div()
                        .absolute()
                        .bottom_0()
                        .left_0()
                        .w_full()
                        .h(px(2.))
                        .bg(accent),
                )
            })
            .when(mark(index), |d| {
                d.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .h_full()
                        .w(px(2.))
                        .bg(accent),
                )
            })
            .when(index + 1 == self.tabs.len() && mark(index + 1), |d| {
                d.child(
                    div()
                        .absolute()
                        .top_0()
                        .right_0()
                        .h_full()
                        .w(px(2.))
                        .bg(accent),
                )
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some(index) = this.position(id) {
                    this.activate(index, window, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(move |this, _, window, cx| this.close_tab(id, window, cx)),
            )
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseUpEvent, window, cx| {
                    let menu = this.position(id).and_then(|i| match &this.tabs[i] {
                        Tab::Vm(tab) => Some(menus::vm_menu(tab.read(cx).guid(), cx)),
                        Tab::Remote(tab) => Some(menus::remote_menu(tab.read(cx).address())),
                        Tab::Welcome(_) | Tab::Settings(_) => None,
                    });
                    if let Some(menu) = menu {
                        menu.show(event.position, window, cx);
                    }
                }),
            )
            .on_drag((), move |_, _, _, cx| {
                let ghost = Ghost::new(&ghost_title, icon, cx).map(Rc::new);
                let follower = ghost.as_ref().map(Rc::downgrade).unwrap_or_default();
                cx.set_global(DraggedTab(Some(id), follower));
                cx.new(|_| DragView(ghost))
            })
    }

    fn render_title_bar(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let tabs: Vec<_> = (0..self.tabs.len())
            .map(|i| {
                let bounds = self.tab_bounds.clone();
                div()
                    .relative()
                    .flex_shrink_0()
                    .h_full()
                    .child(self.render_tab(i, cx))
                    .child(
                        canvas(
                            move |at, _, _| {
                                let mut bounds = bounds.borrow_mut();
                                bounds.truncate(i);
                                bounds.push(at);
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    )
            })
            .collect();
        let debugger = app::settings(cx).debugger_enabled().then(|| {
            let vm = self.debugger_vm(cx);
            let button = bar_button("debugger", "Launch debugger", icons::DEBUG, cx);
            match vm {
                Some(guid) => {
                    button.on_click(move |_, window, cx| menus::launch_debugger(&guid, window, cx))
                }
                None => button.opacity(0.4),
            }
        });
        h_flex()
            .h(STRIP)
            .w_full()
            .flex_shrink_0()
            .child(
                bar_button("rail", "Toggle VM rail", icons::MENU, cx)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle(Side::Rail, cx))),
            )
            .child(
                h_flex()
                    .id("tabs")
                    .h_full()
                    .min_w_0()
                    .overflow_x_scroll()
                    .track_scroll(&self.tab_scroll)
                    .children(tabs),
            )
            .child(
                bar_button("add", "New tab", icons::ADD, cx)
                    .w(px(32.))
                    .on_click(cx.listener(|this, _, window, cx| this.open_welcome(window, cx))),
            )
            .child(
                div()
                    .h_full()
                    .flex_1()
                    .min_w(px(40.))
                    .window_control_area(WindowControlArea::Drag),
            )
            .children(debugger)
            .child(
                bar_button("info", "Toggle info panel", icons::INFO, cx)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle(Side::Flyout, cx))),
            )
            .child(
                bar_button("settings", "Settings", icons::SETTINGS, cx)
                    .on_click(cx.listener(|this, _, window, cx| this.open_settings(window, cx))),
            )
            .child(caption_button(
                "minimize",
                icons::CAPTION_MINIMIZE,
                WindowControlArea::Min,
                cx,
            ))
            .child(caption_button(
                "maximize",
                if window.is_maximized() {
                    icons::CAPTION_RESTORE
                } else {
                    icons::CAPTION_MAXIMIZE
                },
                WindowControlArea::Max,
                cx,
            ))
            .child(caption_button(
                "close-window",
                icons::CAPTION_CLOSE,
                WindowControlArea::Close,
                cx,
            ))
    }

    fn render_splitter(&self, side: Side, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let p = *theme::palette(cx);
        let accent = cx.theme().primary;
        let dragging = self.resize.as_ref().is_some_and(|r| r.side == side);
        let (id, width) = match side {
            Side::Rail => ("rail-splitter", self.rail_panel.width),
            Side::Flyout => ("flyout-splitter", self.flyout_panel.width),
        };
        div()
            .id(id)
            .group(id)
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .h_full()
            .w(SPLITTER)
            .cursor_col_resize()
            .map(|d| match side {
                Side::Rail => d.border_r_1(),
                Side::Flyout => d.border_l_1(),
            })
            .border_color(p.divider)
            .child(
                div()
                    .w(px(3.))
                    .h(px(36.))
                    .rounded_full()
                    .bg(accent)
                    .when(!dragging, |d| {
                        d.invisible().group_hover(id, |d| d.visible())
                    }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    this.resize = Some(Resize {
                        side,
                        start: event.position.x,
                        width,
                    });
                    cx.notify();
                }),
            )
    }
}

fn to_screen(hwnd: isize, position: Point<Pixels>, scale: f32) -> (i32, i32) {
    let physical = |p: Pixels| (f32::from(p) * scale).round() as i32;
    win::client_to_screen(hwnd, physical(position.x), physical(position.y))
}

fn clamp(width: f32, (min, max): (f32, f32)) -> f32 {
    width.clamp(min, max)
}

/// Side panels redraw when they notify, not with the window on every poll.
fn panel<V: Render>(view: &Entity<V>) -> impl IntoElement + use<V> {
    view.clone().cached(StyleRefinement::default().size_full())
}

fn bar_button(id: &'static str, label: &'static str, icon: char, cx: &App) -> Stateful<Div> {
    let p = *theme::palette(cx);
    let ring = cx.theme().ring;
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .tooltip(text_tooltip(label))
        .tab_index(0)
        .border_1()
        .border_color(transparent_black())
        .focus_visible(move |d| d.border_color(ring))
        .occlude()
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .h_full()
        .w(BUTTON)
        .hover(move |d| d.bg(p.hover))
        .active(move |d| d.bg(p.pressed))
        .child(glyph(icon, px(14.)))
}

/// Windows handles the click, and offers snap layouts over the maximize button.
fn caption_button(
    id: &'static str,
    icon: char,
    area: WindowControlArea,
    cx: &App,
) -> impl IntoElement {
    let p = *theme::palette(cx);
    let close = matches!(area, WindowControlArea::Close);
    div()
        .id(id)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .h_full()
        .w(BUTTON)
        .hover(move |d| {
            if close {
                d.bg(rgb(0xC42B1C)).text_color(white())
            } else {
                d.bg(p.hover)
            }
        })
        .window_control_area(area)
        .child(glyph(icon, px(10.)))
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title_bar = self.render_title_bar(window, cx);
        let this = cx.entity();
        let measure = canvas(
            {
                let this = this.clone();
                move |bounds, _, cx| {
                    this.update(cx, |this, cx| {
                        this.content = Some(bounds);
                        this.place_sessions(cx);
                    });
                }
            },
            move |_, _, window, _| {
                let moved = this.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase == DispatchPhase::Capture {
                        let dragging = cx.has_active_drag();
                        moved.update(cx, |this, cx| {
                            this.drag_splitter(event.position.x, cx);
                            if dragging {
                                this.drag_over(event.position, cx);
                                this.move_ghost(event.position, window.scale_factor(), cx);
                            }
                        });
                    }
                });
                let released = this.clone();
                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    released.update(cx, |this, cx| {
                        this.drop_at = None;
                        if this.resize.take().is_some() {
                            this.save_geometry(cx);
                            cx.notify();
                        }
                    });
                    drop_tab(event.position, window, cx);
                });
            },
        );
        let rail = self.rail_panel.open.then(|| {
            div()
                .h_full()
                .flex_shrink_0()
                .w(px(self.rail_panel.width))
                .child(panel(&self.rail))
        });
        let rail_splitter = rail.is_some().then(|| self.render_splitter(Side::Rail, cx));
        let flyout = self.flyout_panel.open.then(|| {
            div()
                .h_full()
                .flex_shrink_0()
                .w(px(self.flyout_panel.width))
                .child(panel(&self.flyout))
        });
        let flyout_splitter = flyout
            .is_some()
            .then(|| self.render_splitter(Side::Flyout, cx));
        v_flex()
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .size_full()
            .bg(theme::palette(cx).tint)
            .text_color(cx.theme().foreground)
            .text_size(BODY)
            .on_action(cx.listener(|this, _: &NextTab, window, cx| {
                this.activate((this.active + 1) % this.tabs.len().max(1), window, cx)
            }))
            .on_action(cx.listener(|this, _: &PreviousTab, window, cx| {
                let last = this.tabs.len().saturating_sub(1);
                this.activate(this.active.checked_sub(1).unwrap_or(last), window, cx)
            }))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                if let Some(tab) = this.active_tab().map(Tab::id) {
                    this.close_tab(tab, window, cx);
                }
            }))
            .child(title_bar)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .children(rail)
                    .children(rail_splitter)
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(measure.absolute().size_full())
                            .children(self.active_tab().map(Tab::view)),
                    )
                    .children(flyout_splitter)
                    .children(flyout),
            )
    }
}

// Moving tabs between windows

struct Drop {
    source: WindowEntry,
    tab: EntityId,
}

/// Decides where a dragged tab goes, now that the button is up. No window is created
/// before this point.
fn drop_tab(position: Point<Pixels>, window: &mut Window, cx: &mut App) {
    let Some(tab) = cx.default_global::<DraggedTab>().0.take() else {
        return;
    };
    // Escape ended the drag.
    if !cx.has_active_drag() {
        return;
    }
    let source_hwnd = win::hwnd_of(window);
    let scale = window.scale_factor();
    let (x, y) = to_screen(source_hwnd, position, scale);
    let under = win::root_at(x, y);
    let in_strip = |hwnd: isize| {
        let (left, top) = win::client_to_screen(hwnd, 0, 0);
        let scale = win::dpi(hwnd) as f32 / 96.;
        let strip = (f32::from(STRIP) * scale) as i32;
        (top..top + strip)
            .contains(&y)
            .then(|| px((x - left) as f32 / scale))
    };
    let windows = &cx.global::<Shell>().windows;
    let entry = |hwnd: isize| windows.iter().find(|w| w.hwnd == hwnd).cloned();
    let Some(from) = entry(source_hwnd) else {
        return;
    };
    // Only the strip takes a tab. A window's body, guest included, counts as outside.
    let target = entry(under).and_then(|w| Some((in_strip(under)?, w)));
    hyprv_core::log!(
        "[drag] dropped at {x},{y} strip={:?}",
        target.as_ref().map(|(_, w)| w.hwnd)
    );
    let source = from.workspace.clone();
    let Ok((index, lone)) = source.read_with(cx, |ws, _| (ws.position(tab), ws.tabs.len() == 1))
    else {
        return;
    };
    let Some(index) = index else { return };
    let drop = Drop { source: from, tab };
    match target {
        Some((x, to)) if to.hwnd == source_hwnd => {
            window.defer(cx, move |window, cx| {
                _ = source.update(cx, |ws, cx| {
                    let slot = ws.slot_at(x);
                    ws.reorder(index, slot, window, cx);
                });
            });
        }
        Some((x, to)) => {
            let slot = to.workspace.read_with(cx, |ws, _| ws.slot_at(x)).ok();
            move_tab(drop, to, slot, cx);
        }
        // A window of its own would only recreate the window it is alone in.
        None if lone => {}
        None => {
            tear_out(drop, (x, y), torn_size(source_hwnd), scale, cx);
        }
    }
}

fn move_tab(drop: Drop, to: WindowEntry, slot: Option<usize>, cx: &mut App) {
    cx.spawn(async move |cx| {
        if let Err(e) = adopt(drop, &to, slot, cx) {
            hyprv_core::log!("[drag] move failed: {e:#}");
            return;
        }
        bring_forward(&to, cx);
    })
    .detach();
}

/// Activates a window and gives its session the focus.
fn bring_forward(window: &WindowEntry, cx: &mut AsyncApp) {
    win::activate(window.hwnd);
    _ = window.workspace.update(cx, |ws, cx| ws.focus_session(cx));
}

/// The size of the window a tab is torn from, unless that one fills its screen.
fn torn_size(source: isize) -> (i32, i32) {
    let (w, h) = win::window_rect(source).map_or((1000, 700), |r| (r.w, r.h));
    match win::work_area(source) {
        Some(area) if w >= area.w && h >= area.h => (area.w * 2 / 3, area.h * 2 / 3),
        _ => (w, h),
    }
}

fn tear_out(drop: Drop, at: (i32, i32), (w, h): (i32, i32), scale: f32, cx: &mut App) {
    // Without bounds GPUI copies the active window's state, maximized included, and
    // placing a maximized window leaves it with the square frame of one.
    let logical = |v: i32| px(v as f32 / scale);
    let bounds = Bounds::new(
        point(logical(at.0), logical(at.1)),
        size(logical(w), logical(h)),
    );
    let opened = open_window(false, Some(bounds), cx);
    cx.spawn(async move |cx| {
        let moved: Result<()> = async {
            let to = opened.await?;
            win::place_window(to.hwnd, Some(at), w, h);
            adopt(drop, &to, None, cx)?;
            // Last: closing or refocusing the source would come out on top otherwise.
            bring_forward(&to, cx);
            Ok(())
        }
        .await;
        if let Err(e) = moved {
            hyprv_core::log!("[drag] tear-out failed: {e:#}");
        }
    })
    .detach();
}

/// Moves a tab, its session untouched. The popup changes owner before the source window
/// can close and take it along.
fn adopt(drop: Drop, to: &WindowEntry, slot: Option<usize>, cx: &mut AsyncApp) -> Result<()> {
    let Drop { source, tab } = drop;
    let taken = source.handle.update(cx, |_, window, cx| {
        source.workspace.update(cx, |ws, cx| {
            let index = ws.position(tab)?;
            let was_active = index == ws.active;
            let tab = ws.take(index);
            tab.rehost(to.hwnd, cx);
            if was_active && !ws.tabs.is_empty() {
                ws.activate(ws.active, window, cx);
            }
            cx.notify();
            Some(tab)
        })
    })??;
    let Some(tab) = taken else { return Ok(()) };
    to.handle.update(cx, |_, window, cx| {
        to.workspace.update(cx, |ws, cx| {
            let older = match &tab {
                Tab::Settings(_) => ws.tabs.iter().find(|t| matches!(t, Tab::Settings(_))),
                _ => None,
            };
            let older = older.map(Tab::id);
            ws.insert(tab, slot, window, cx);
            if let Some(older) = older {
                ws.close_tab(older, window, cx);
            }
        })
    })??;
    source.handle.update(cx, |_, window, cx| {
        source.workspace.update(cx, |ws, cx| {
            if !ws.tabs.is_empty() {
                ws.save_tabs(cx);
            } else if ws.primary {
                ws.open_welcome(window, cx);
            } else {
                window.remove_window();
            }
        })
    })??;
    hyprv_core::log!("[drag] tab moved to {:#x}", to.hwnd);
    Ok(())
}

// Opening windows

fn open_window(
    primary: bool,
    bounds: Option<Bounds<Pixels>>,
    cx: &mut App,
) -> Task<Result<WindowEntry>> {
    let options = WindowOptions {
        window_bounds: bounds.map(WindowBounds::Windowed),
        titlebar: Some(TitlebarOptions {
            title: Some("hyprv".into()),
            appears_transparent: true,
            ..Default::default()
        }),
        window_min_size: Some(MIN_SIZE),
        ..Default::default()
    };
    let workspace = Rc::new(RefCell::new(None));
    let created = workspace.clone();
    let opened = cx.open_window(options, move |window, cx| {
        let view = cx.new(|cx| Workspace::new(primary, window, cx));
        *created.borrow_mut() = Some(view.downgrade());
        // The root's own background would hide the backdrop.
        cx.new(|cx| component::Root::new(view, window, cx).bg(transparent_black()))
    });
    cx.spawn(async move |cx| {
        let handle = opened.await?.into();
        let workspace = workspace.take().context("the window has no content")?;
        let hwnd = workspace.read_with(cx, |ws, _| ws.hwnd)?;
        Ok(WindowEntry {
            hwnd,
            handle,
            workspace,
        })
    })
}

/// Opens the main window with the saved layout and tabs.
pub fn open_primary(cx: &mut App) {
    let saved = app::settings(cx).window_geometry();
    let has_size = saved.width > 0 && saved.height > 0;
    let at = saved
        .position
        // Its monitor may be gone.
        .filter(|&(x, y)| win::on_a_monitor(x + 16, y + 16));
    let opened = open_window(true, None, cx);
    cx.spawn(async move |cx| {
        let window = match opened.await {
            Ok(window) => window,
            Err(e) => {
                hyprv_core::log!("[window] {e:#}");
                cx.update(|cx| cx.quit());
                return;
            }
        };
        if has_size {
            win::place_window(window.hwnd, at, saved.width, saved.height);
        }
        let restored = window.handle.update(cx, |_, win, cx| {
            window.workspace.update(cx, |ws, cx| {
                ws.settled = true;
                ws.restore_tabs(win, cx);
            })
        });
        if !matches!(restored, Ok(Ok(()))) {
            hyprv_core::log!("[window] closed before its tabs were restored");
        }
        cx.update(|cx| {
            if let Some(warning) = app::settings(cx).load_warning().map(str::to_owned) {
                dialogs::notice_over(Sign::Warning, window.handle, "Settings", warning, cx);
            }
        });
    })
    .detach();
}

// What pages and menus call. Each defers, so callers may be inside any entity's update,
// and each takes a dialog's window as well as a workspace's.

fn in_workspace(
    window: &Window,
    cx: &mut App,
    run: impl FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) + 'static,
) {
    let id = window.window_handle().window_id();
    cx.defer(move |cx| {
        let Some(entry) = dialogs::workspace_window(id, cx).or_else(|| app::front_window(cx))
        else {
            return;
        };
        _ = entry.handle.update(cx, |_, window, cx| {
            _ = entry.workspace.update(cx, |ws, cx| run(ws, window, cx));
        });
    });
}

/// The open tab that `matches`, in any window.
fn find_tab(cx: &App, matches: impl Fn(&Tab, &App) -> bool) -> Option<(WindowEntry, Tab)> {
    cx.global::<Shell>().windows.iter().find_map(|entry| {
        let workspace = entry.workspace.upgrade()?;
        let tabs = &workspace.read(cx).tabs;
        let tab = tabs.iter().find(|tab| matches(tab, cx))?;
        Some((entry.clone(), tab.clone()))
    })
}

fn find_vm(guid: &str, cx: &App) -> Option<(WindowEntry, Tab)> {
    find_tab(
        cx,
        |tab, cx| matches!(tab, Tab::Vm(tab) if tab.read(cx).guid().eq_ignore_ascii_case(guid)),
    )
}

fn find_remote(address: &str, cx: &App) -> Option<(WindowEntry, Tab)> {
    find_tab(
        cx,
        |tab, cx| matches!(tab, Tab::Remote(tab) if tab.read(cx).address().eq_ignore_ascii_case(address)),
    )
}

fn reveal(entry: WindowEntry, tab: EntityId, cx: &mut App) {
    cx.spawn(async move |cx| {
        _ = entry.handle.update(cx, |_, window, cx| {
            _ = entry.workspace.update(cx, |ws, cx| {
                if let Some(index) = ws.position(tab) {
                    ws.activate(index, window, cx);
                }
            });
        });
        bring_forward(&entry, cx);
    })
    .detach();
}

/// Shows an open session tab, or opens one here. Sessions are unique across windows:
/// a second connection to the same console would end the first, which would then
/// reconnect and end the second.
fn open_session(
    window: &Window,
    cx: &mut App,
    existing: Option<(WindowEntry, Tab)>,
    create: impl FnOnce(&mut Context<Workspace>) -> Tab + 'static,
) {
    let here = dialogs::workspace_window(window.window_handle().window_id(), cx);
    match existing {
        Some((entry, tab)) if here.is_some_and(|h| h.hwnd != entry.hwnd) => {
            reveal(entry, tab.id(), cx)
        }
        Some((_, tab)) => in_workspace(window, cx, move |ws, window, cx| {
            if let Some(index) = ws.position(tab.id()) {
                ws.activate(index, window, cx);
            }
        }),
        None => in_workspace(window, cx, move |ws, window, cx| {
            let tab = create(cx);
            ws.insert(tab, None, window, cx);
        }),
    }
}

/// Opens a VM's tab, or shows the one already open.
pub fn open_vm(guid: &str, window: &Window, cx: &mut App) {
    app::settings(cx).bump_recent(guid, RecentKind::Vm);
    app::settings_changed(cx);
    let existing = find_vm(guid, cx);
    let guid = guid.to_owned();
    open_session(window, cx, existing, move |cx| {
        Tab::Vm(cx.new(|cx| VmTab::new(guid, cx)))
    });
}

/// Opens a saved remote host's tab and connects, or shows the one already open.
pub fn open_remote(address: &str, window: &Window, cx: &mut App) {
    app::settings(cx).bump_recent(address, RecentKind::Remote);
    app::settings_changed(cx);
    let existing = find_remote(address, cx);
    let address = address.to_owned();
    open_session(window, cx, existing, move |cx| {
        Tab::Remote(cx.new(|cx| RemoteTab::new(address, true, cx)))
    });
}

/// Closes the welcome tab a session was opened from, unless the user keeps those. Call
/// after [`open_vm`] or [`open_remote`].
pub fn leave_welcome(page: EntityId, window: &Window, cx: &mut App) {
    if !app::settings(cx).keep_home_tab_open() {
        in_workspace(window, cx, move |ws, window, cx| {
            // Still in front: the session is open in another window. Closing the page
            // could then close this window with it.
            if ws.position(page) != Some(ws.active) {
                ws.close_tab(page, window, cx);
            }
        });
    }
}

/// Points the info panel at the VM selected on a page.
pub fn select_vm(guid: Option<String>, window: &Window, cx: &mut App) {
    in_workspace(window, cx, move |ws, _, cx| {
        if ws.flyout_panel.open {
            ws.flyout.update(cx, |flyout, cx| flyout.set_vm(guid, cx));
        }
    });
}

/// Reconnects a VM's live session after its connection options changed.
pub fn reapply_vm_options(guid: &str, cx: &mut App) {
    if let Some((_, Tab::Vm(tab))) = find_vm(guid, cx) {
        cx.defer(move |cx| tab.update(cx, |tab, cx| tab.reapply_options(cx)));
    }
}

/// Reconnects a host's live session after it was edited, possibly to another address.
pub fn reapply_remote_options(old_address: &str, address: &str, cx: &mut App) {
    if let Some((entry, Tab::Remote(tab))) = find_remote(old_address, cx) {
        let address = address.to_owned();
        cx.defer(move |cx| {
            tab.update(cx, |tab, cx| {
                tab.set_address(address, cx);
                tab.reapply_options(cx);
            });
            _ = entry.workspace.update(cx, |ws, cx| ws.save_tabs(cx));
        });
    }
}

/// Removes a saved host and closes its tab.
pub fn forget_remote(address: &str, cx: &mut App) {
    if let Some((entry, tab)) = find_remote(address, cx) {
        cx.defer(move |cx| {
            _ = entry.handle.update(cx, |_, window, cx| {
                _ = entry
                    .workspace
                    .update(cx, |ws, cx| ws.close_tab(tab.id(), window, cx));
            });
        });
    }
    let settings = app::settings(cx);
    settings.remove_remote_host(address);
    settings.forget_recent(address);
    app::settings_changed(cx);
}

pub fn open_new_vm(window: &Window, cx: &mut App) {
    dialogs::open(
        Sign::About(IconName::Monitor),
        "New Virtual Machine",
        NewVm::SIZE,
        window,
        cx,
        |window, cx| cx.new(|cx| NewVm::new(window, cx)),
    );
}

pub fn open_vm_settings(guid: &str, window: &Window, cx: &mut App) {
    let name = app::vms(cx).by_guid(guid).map(|vm| vm.element_name);
    let title = format!("Settings for {}", name.as_deref().unwrap_or(guid));
    let guid = guid.to_owned();
    let sign = Sign::About(IconName::Settings);
    dialogs::open(sign, title, VmSettings::SIZE, window, cx, |window, cx| {
        cx.new(|cx| VmSettings::new(guid, window, cx))
    });
}

/// Adds a remote host, or edits the one at `address`.
pub fn open_remote_dialog(address: Option<String>, window: &Window, cx: &mut App) {
    let title = match address {
        Some(_) => "Edit remote host",
        None => "Add remote host",
    };
    let sign = Sign::About(IconName::Plug);
    dialogs::open(
        sign,
        title,
        RemoteHostDialog::SIZE,
        window,
        cx,
        |window, cx| cx.new(|cx| RemoteHostDialog::new(address, window, cx)),
    );
}
