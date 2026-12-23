//! Form controls bound to a value of the page. The page's value is the truth: typing
//! writes it, and a control repaints when something else changed it.

use std::{collections::HashMap, rc::Rc};

use gpui_kit::{
    component::{
        Disableable as _, IndexPath, Sizable as _,
        button::Button,
        checkbox::Checkbox,
        h_flex,
        input::{Input, InputEvent, InputState, NumberInput, Textarea, TextareaState},
        searchable_list::SearchableListItem,
        select::{Select, SelectEvent, SelectState},
        slider::{Slider, SliderEvent, SliderState},
        switch::Switch,
        v_flex,
    },
    prelude::*,
    *,
};

use super::VmSettings;
use crate::theme;

type Get<T> = Rc<dyn Fn(&VmSettings) -> T>;
type Set<T> = Rc<dyn Fn(&mut VmSettings, T)>;

/// The state behind the controls on screen, by ID.
#[derive(Default)]
pub struct Controls {
    texts: HashMap<SharedString, Text<InputState>>,
    areas: HashMap<SharedString, Text<TextareaState>>,
    selects: HashMap<SharedString, Choices>,
    sliders: HashMap<SharedString, Slide>,
}

struct Text<S> {
    state: Entity<S>,
    /// The page's value as text when the two last agreed. The control may show
    /// something else while the user types.
    known: String,
    get: Get<String>,
    set: Set<String>,
    _events: Subscription,
}

struct Choices {
    state: Entity<SelectState<Vec<Choice>>>,
    items: Vec<SharedString>,
    known: Option<usize>,
    set: Set<usize>,
    _events: Subscription,
}

struct Slide {
    state: Entity<SliderState>,
    known: f32,
    set: Set<f32>,
    _events: Subscription,
}

/// Names can repeat, so an item is identified by its place.
#[derive(Clone)]
pub struct Choice {
    title: SharedString,
    index: usize,
}

impl SearchableListItem for Choice {
    type Value = usize;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn value(&self) -> &usize {
        &self.index
    }
}

/// How a number is shown and what may be typed.
#[derive(Clone, Copy)]
pub struct Number {
    pub min: u64,
    pub max: u64,
    /// Added or removed by the buttons. Without a step there are no buttons.
    pub step: Option<u64>,
    /// The value stored for a shown 1.
    pub scale: u64,
    /// Shows zero as an empty box.
    pub blank_zero: bool,
}

impl Number {
    pub const fn new(min: u64, max: u64) -> Self {
        Self {
            min,
            max,
            step: None,
            scale: 1,
            blank_zero: false,
        }
    }

    pub const fn step(self, step: u64) -> Self {
        Self {
            step: Some(step),
            ..self
        }
    }

    pub const fn optional(self) -> Self {
        Self {
            blank_zero: true,
            ..self
        }
    }

    /// Up to three decimals; the stored value is in thousandths.
    pub const fn thousandths(self) -> Self {
        Self {
            scale: 1000,
            ..self
        }
    }

    fn format(&self, value: u64) -> String {
        if value == 0 && self.blank_zero {
            String::new()
        } else {
            (value as f64 / self.scale as f64).to_string()
        }
    }

    /// `None` leaves the value alone.
    fn parse(&self, text: &str) -> Option<u64> {
        let text = text.trim();
        if text.is_empty() {
            return self.blank_zero.then_some(0);
        }
        let shown = text.parse::<f64>().ok().filter(|v| v.is_finite())?;
        let shown = shown.clamp(self.min as f64, self.max as f64);
        Some((shown * self.scale as f64).round() as u64)
    }

    fn accepts(&self, text: &str) -> bool {
        let (whole, decimals) = text.split_once('.').unwrap_or((text, ""));
        let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        digits(whole)
            && digits(decimals)
            && decimals.len() <= 3
            && (self.scale > 1 || !text.contains('.'))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "a control is an ID, a name, a range, both directions of the binding, and GPUI"
)]
impl VmSettings {
    /// A one-line text box. `get` also normalizes what was typed, on leaving the box.
    pub fn text(
        &mut self,
        id: impl Into<SharedString>,
        label: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        get: impl Fn(&Self) -> String + 'static,
        set: impl Fn(&mut Self, String) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Input {
        let placeholder = placeholder.into();
        let state = self.text_state(
            id.into(),
            |input| input.placeholder(placeholder),
            Rc::new(get),
            Rc::new(set),
            window,
            cx,
        );
        Input::new(&state).small().aria_label(label)
    }

    pub fn number(
        &mut self,
        id: impl Into<SharedString>,
        label: impl Into<SharedString>,
        number: Number,
        get: impl Fn(&Self) -> u64 + 'static,
        set: impl Fn(&mut Self, u64) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> NumberInput {
        // Leaving the box clamps it, which must not touch a value Hyper-V reported.
        let shown = get(self) as f64 / number.scale as f64;
        let state = self.text_state(
            id.into(),
            |input| {
                input
                    .min(shown.min(number.min as f64))
                    .max(shown.max(number.max as f64))
                    .step(number.step.unwrap_or(1) as f64)
                    .validate(move |text, _| number.accepts(text))
            },
            Rc::new(move |page| number.format(get(page))),
            Rc::new(move |page, text| {
                if let Some(value) = number.parse(&text) {
                    set(page, value);
                }
            }),
            window,
            cx,
        );
        NumberInput::new(&state)
            .small()
            .stepper(number.step.is_some())
            .accessibility_label(label)
            .flex_none()
            .w(px(if number.step.is_some() { 140. } else { 80. }))
    }

    fn text_state(
        &mut self,
        id: SharedString,
        configure: impl FnOnce(InputState) -> InputState,
        get: Get<String>,
        set: Set<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let value = get(self);
        if let Some(text) = self.controls.texts.get_mut(&id) {
            if text.known != value {
                text.state
                    .update(cx, |input, cx| input.set_value(value.clone(), window, cx));
                text.known = value;
            }
            // Devices can change places between frames.
            text.get = get;
            text.set = set;
            return text.state.clone();
        }
        let state =
            cx.new(|cx| configure(InputState::new(window, cx)).default_value(value.clone()));
        let events = cx.subscribe_in(&state, window, {
            let id = id.clone();
            move |page, state, event, window, cx| match event {
                InputEvent::Change => {
                    let Some(text) = page.controls.texts.get(&id) else {
                        return;
                    };
                    let (get, set) = (text.get.clone(), text.set.clone());
                    set(page, state.read(cx).value().into());
                    let known = get(page);
                    if let Some(text) = page.controls.texts.get_mut(&id) {
                        text.known = known;
                    }
                    cx.notify();
                }
                InputEvent::Blur | InputEvent::PressEnter { .. } => {
                    if let Some(text) = page.controls.texts.get(&id)
                        && state.read(cx).value() != text.known.as_str()
                    {
                        let known = text.known.clone();
                        state.update(cx, |input, cx| input.set_value(known, window, cx));
                    }
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        page.save(window, cx);
                    }
                }
                InputEvent::Focus => {}
            }
        });
        let text = Text {
            state: state.clone(),
            known: value,
            get,
            set,
            _events: events,
        };
        self.controls.texts.insert(id, text);
        state
    }

    pub fn text_area(
        &mut self,
        id: &'static str,
        label: &'static str,
        get: impl Fn(&Self) -> String + 'static,
        set: impl Fn(&mut Self, String) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Textarea {
        let id = SharedString::from(id);
        let value = get(self);
        if let Some(area) = self.controls.areas.get_mut(&id) {
            if area.known != value {
                area.state
                    .update(cx, |input, cx| input.set_value(value.clone(), window, cx));
                area.known = value;
            }
            return Textarea::new(&area.state).aria_label(label);
        }
        let state = cx.new(|cx| TextareaState::new(window, cx).default_value(value.clone()));
        let events = cx.subscribe(&state, {
            let id = id.clone();
            move |page, state, event, cx| {
                if !matches!(event, InputEvent::Change) {
                    return;
                }
                let Some(area) = page.controls.areas.get(&id) else {
                    return;
                };
                let (get, set) = (area.get.clone(), area.set.clone());
                set(page, state.read(cx).value().into());
                let known = get(page);
                if let Some(area) = page.controls.areas.get_mut(&id) {
                    area.known = known;
                }
                cx.notify();
            }
        });
        let area = Text {
            state: state.clone(),
            known: value,
            get: Rc::new(get),
            set: Rc::new(set),
            _events: events,
        };
        self.controls.areas.insert(id, area);
        Textarea::new(&state).aria_label(label)
    }

    /// A list to pick from. `selected` is `None` when nothing fits.
    pub fn choice(
        &mut self,
        id: impl Into<SharedString>,
        label: impl Into<SharedString>,
        items: Vec<SharedString>,
        selected: Option<usize>,
        set: impl Fn(&mut Self, usize) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Select<Vec<Choice>> {
        let id = id.into();
        let choices = |items: &[SharedString]| -> Vec<Choice> {
            let choice = |(index, title): (usize, &SharedString)| Choice {
                title: title.clone(),
                index,
            };
            items.iter().enumerate().map(choice).collect()
        };
        let at = |index: Option<usize>| index.map(|row| IndexPath::default().row(row));
        if let Some(found) = self.controls.selects.get_mut(&id) {
            let new_items = found.items != items;
            if new_items || found.known != selected {
                found.state.update(cx, |state, cx| {
                    if new_items {
                        state.set_items(choices(&items), window, cx);
                    }
                    state.set_selected_index(at(selected), window, cx);
                });
                found.items = items;
                found.known = selected;
            }
            found.set = Rc::new(set);
            return Select::new(&found.state).small().accessibility_label(label);
        }
        let state = cx.new(|cx| SelectState::new(choices(&items), at(selected), window, cx));
        let events = cx.subscribe(&state, {
            let id = id.clone();
            move |page, _, event, cx| {
                let SelectEvent::Confirm(Some(index)) = event else {
                    return;
                };
                if let Some(select) = page.controls.selects.get_mut(&id) {
                    select.known = Some(*index);
                    let set = select.set.clone();
                    set(page, *index);
                    cx.notify();
                }
            }
        });
        let select = Choices {
            state: state.clone(),
            items,
            known: selected,
            set: Rc::new(set),
            _events: events,
        };
        self.controls.selects.insert(id, select);
        Select::new(&state).small().accessibility_label(label)
    }

    pub fn slider(
        &mut self,
        id: &'static str,
        label: &'static str,
        (max, step): (f32, f32),
        value: f32,
        set: impl Fn(&mut Self, f32) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Slider {
        let id = SharedString::from(id);
        if let Some(slide) = self.controls.sliders.get_mut(&id) {
            if slide.known != value {
                slide
                    .state
                    .update(cx, |state, cx| state.set_value(value, window, cx));
                slide.known = value;
            }
            return Slider::new(&slide.state).accessibility_label(label);
        }
        let state = cx.new(|_| {
            let state = SliderState::new().max(max).step(step);
            state.default_value(value)
        });
        let events = cx.subscribe(&state, {
            let id = id.clone();
            move |page, _, event, cx| {
                let (SliderEvent::Change(value) | SliderEvent::Release(value)) = event;
                if let Some(slide) = page.controls.sliders.get_mut(&id) {
                    slide.known = value.start();
                    let set = slide.set.clone();
                    set(page, value.start());
                    cx.notify();
                }
            }
        });
        let slide = Slide {
            state: state.clone(),
            known: value,
            set: Rc::new(set),
            _events: events,
        };
        self.controls.sliders.insert(id, slide);
        Slider::new(&state).accessibility_label(label)
    }
}

pub fn checkbox(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    checked: bool,
    enabled: bool,
    set: impl Fn(&mut VmSettings, bool) + 'static,
    cx: &Context<VmSettings>,
) -> Checkbox {
    let label = label.into();
    let muted = theme::palette(cx).text_tertiary;
    Checkbox::new(id.into())
        .accessibility_label(label.clone())
        // The component's own label cuts off descenders at this size.
        .child(
            div()
                .line_height(px(17.))
                .when(!enabled, |d| d.text_color(muted))
                .child(label),
        )
        .small()
        .checked(checked)
        .disabled(!enabled)
        .on_change(cx.listener(move |page, checked: &bool, _, cx| {
            set(page, *checked);
            cx.notify();
        }))
}

pub fn switch(
    id: &'static str,
    label: &'static str,
    on: bool,
    enabled: bool,
    set: impl Fn(&mut VmSettings, bool) + 'static,
    cx: &Context<VmSettings>,
) -> Switch {
    Switch::new(id)
        .small()
        .label(if on { "On" } else { "Off" })
        .accessibility_label(label)
        .checked(on)
        .disabled(!enabled)
        // A disabled switch otherwise looks like one that works.
        .when(!enabled, |s| s.opacity(0.5))
        .on_change(cx.listener(move |page, on: &bool, _, cx| {
            set(page, *on);
            cx.notify();
        }))
}

pub fn button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    enabled: bool,
    click: impl Fn(&mut VmSettings, &mut Window, &mut Context<VmSettings>) + 'static,
    cx: &Context<VmSettings>,
) -> Button {
    Button::new(id.into())
        .small()
        .label(label)
        .disabled(!enabled)
        .on_click(cx.listener(move |page, _, window, cx| click(page, window, cx)))
}

/// A form line whose label column is `width` wide.
pub fn line(label: impl Into<SharedString>, width: f32, control: impl IntoElement) -> Div {
    h_flex()
        .w_full()
        .gap_2()
        .min_h(px(26.))
        .child(div().w(px(width)).flex_none().child(label.into()))
        .child(h_flex().flex_1().min_w_0().gap_2().child(control))
}

pub fn heading(text: &'static str) -> Div {
    div().pt_2().font_weight(FontWeight::SEMIBOLD).child(text)
}

/// Explanatory text under a title or a control.
pub fn hint(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .text_color(theme::palette(cx).text_secondary)
        .child(text.into())
}

pub fn fine_print(text: impl Into<SharedString>, cx: &App) -> Div {
    hint(text, cx).text_size(px(11.))
}

pub fn card(cx: &App) -> Div {
    let p = theme::palette(cx);
    v_flex()
        .w_full()
        .gap_1()
        .p_2()
        .rounded(px(4.))
        .border_1()
        .border_color(p.divider)
        .bg(p.hover)
}

#[cfg(test)]
mod tests {
    use super::Number;

    #[test]
    fn numbers_are_clamped_and_scaled() {
        let percent = Number::new(0, 100).thousandths();
        assert_eq!(percent.format(12_500), "12.5");
        assert_eq!(percent.parse("12.5"), Some(12_500));
        assert_eq!(percent.parse("250"), Some(100_000));
        assert!(percent.accepts("1.125") && !percent.accepts("1.1255") && !percent.accepts("-1"));

        let size = Number::new(32, 1024);
        assert_eq!(size.parse("5"), Some(32));
        assert_eq!(size.parse(""), None);
        assert!(!size.accepts("5.5"));
        assert_eq!(size.optional().parse(""), Some(0));
        assert_eq!(size.optional().format(0), "");
    }
}
