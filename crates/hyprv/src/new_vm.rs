//! The dialog that creates a VM.

use std::{path::Path, time::Duration};

use gpui_kit::{
    component::{
        Disableable as _, IndexPath, Sizable as _,
        alert::Alert,
        button::{Button, ButtonVariants as _},
        checkbox::Checkbox,
        h_flex,
        input::{Input, InputEvent, InputState, MovePageDown, MovePageUp, NumberInput},
        searchable_list::SearchableListItem,
        select::{Select, SelectEvent, SelectState},
        spinner::Spinner,
        v_flex,
    },
    prelude::*,
    *,
};
use hyprv_core::vm::{CreatedVm, NewVmConfig, NewVmDisk};
use windows::Win32::System::Threading::{ALL_PROCESSOR_GROUPS, GetActiveProcessorCount};

use crate::{
    app,
    dialogs::{self, Submit, frame},
    sign::Sign,
    theme::{self, BODY},
    ui, workspace,
};

const NUMBER_WIDTH: Pixels = px(200.);
const CHOICE_WIDTH: Pixels = px(280.);
/// How long to wait for the new VM to appear in the list before opening its tab.
const APPEAR_TIMEOUT: Duration = Duration::from_secs(15);
const BYTES_PER_GB: u64 = 1 << 30;

#[derive(Clone)]
struct Choice<T> {
    label: SharedString,
    value: T,
}

impl<T: Clone + PartialEq> SearchableListItem for Choice<T> {
    type Value = T;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &T {
        &self.value
    }
}

type Choices<T> = Entity<SelectState<Vec<Choice<T>>>>;

fn choice<T>(label: impl Into<SharedString>, value: T) -> Choice<T> {
    Choice {
        label: label.into(),
        value,
    }
}

fn choices<T: Clone + PartialEq + 'static>(
    items: Vec<Choice<T>>,
    selected: Option<usize>,
    window: &mut Window,
    cx: &mut App,
) -> Choices<T> {
    let selected = selected.map(|row| IndexPath::default().row(row));
    cx.new(|cx| SelectState::new(items, selected, window, cx))
}

fn select<T: Clone + PartialEq + 'static>(
    state: &Choices<T>,
    name: &'static str,
    width: Pixels,
    disabled: bool,
    placeholder: &'static str,
) -> Div {
    // The menu takes the width of the box around the control, not of the control.
    div().flex_none().w(width).child(
        Select::new(state)
            .small()
            .text_size(BODY)
            .placeholder(placeholder)
            .accessibility_label(name)
            .disabled(disabled),
    )
}

struct NumberField {
    state: Entity<InputState>,
    min: f64,
    max: f64,
    page: f64,
}

impl NumberField {
    fn new(
        value: u32,
        range: (u32, u32),
        step: u32,
        page: u32,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let (min, max) = (range.0.into(), range.1.into());
        Self {
            state: cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(value.to_string())
                    .min(min)
                    .max(max)
                    .step(f64::from(step))
            }),
            min,
            max,
            page: page.into(),
        }
    }

    /// The whole number in range that the text stands for, or `None` when it is blank.
    fn value(&self, cx: &App) -> Option<u32> {
        let value: f64 = self.state.read(cx).unmask_value().trim().parse().ok()?;
        Some(value.clamp(self.min, self.max) as u32)
    }

    fn render(&self, name: &'static str, disabled: bool) -> Div {
        let page = |delta: f64| {
            let (state, min, max) = (self.state.clone(), self.min, self.max);
            move |window: &mut Window, cx: &mut App| {
                cx.stop_propagation();
                state.update(cx, |state, cx| {
                    let value: f64 = state.unmask_value().trim().parse().unwrap_or(0.);
                    let value = (value + delta).clamp(min, max);
                    state.set_value(value.to_string(), window, cx);
                });
            }
        };
        let (up, down) = (page(self.page), page(-self.page));
        h_flex()
            .flex_none()
            .w(NUMBER_WIDTH)
            .capture_action(move |_: &MovePageUp, window, cx| up(window, cx))
            .capture_action(move |_: &MovePageDown, window, cx| down(window, cx))
            .child(
                NumberInput::new(&self.state)
                    .small()
                    .accessibility_label(name)
                    .disabled(disabled),
            )
    }
}

/// What the form needs from the host before it can be submitted.
struct Defaults {
    switches: Vec<String>,
    vhd_dir: String,
    vm_dir: String,
    errors: Vec<String>,
}

struct Problem {
    title: &'static str,
    message: SharedString,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Loading,
    Ready,
    Creating,
}

pub struct NewVm {
    phase: Phase,
    problem: Option<Problem>,
    /// Holds the focus while the controls are disabled.
    focus: FocusHandle,

    name: Entity<InputState>,
    generation: Choices<u8>,
    memory: NumberField,
    memory_preset: Choices<u32>,
    dynamic_memory: bool,
    processors: NumberField,

    disk_mode: Choices<NewVmDisk>,
    disk_size: NumberField,
    dynamic_disk: bool,
    disk_path: Entity<InputState>,
    /// The user chose the path, so it no longer follows the name.
    custom_disk_path: bool,
    existing_disk: Entity<InputState>,
    vhd_dir: String,

    switch: Choices<Option<String>>,
    iso: Entity<InputState>,
    custom_location: bool,
    location: Entity<InputState>,
    _subscriptions: [Subscription; 4],
}

impl NewVm {
    pub const SIZE: Size<Pixels> = Size {
        width: px(660.),
        height: px(710.),
    };

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let text = |placeholder: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
        };
        let name = text("New virtual machine", window, cx);
        name.update(cx, |name, cx| name.focus(window, cx));
        let disk_path = text("Choose where the .vhdx is created", window, cx);
        let memory_preset = choices(
            [1, 2, 4, 8, 16, 32]
                .map(|gb| choice(format!("{gb} GB"), gb * 1024))
                .into(),
            None,
            window,
            cx,
        );
        let disk_mode = choices(
            vec![
                choice("Create a virtual hard disk", NewVmDisk::CreateNew),
                choice("Use an existing virtual hard disk", NewVmDisk::UseExisting),
                choice("Attach a hard disk later", NewVmDisk::None),
            ],
            Some(0),
            window,
            cx,
        );
        let subscriptions = [
            cx.subscribe_in(&name, window, |this, _, event, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.derive_disk_path(window, cx);
                }
            }),
            cx.subscribe(&disk_path, |this, path, event, cx| {
                if matches!(event, InputEvent::Change) {
                    this.custom_disk_path = !path.read(cx).value().trim().is_empty();
                }
            }),
            cx.subscribe_in(&memory_preset, window, |this, _, event, window, cx| {
                if let SelectEvent::Confirm(Some(mb)) = event {
                    this.memory.state.update(cx, |memory, cx| {
                        memory.set_value(mb.to_string(), window, cx);
                    });
                }
            }),
            cx.subscribe(&disk_mode, |_, _, _: &SelectEvent<_>, cx| cx.notify()),
        ];
        let logical_processors = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };

        let this = Self {
            phase: Phase::Loading,
            problem: None,
            focus: cx.focus_handle(),
            name,
            generation: choices(
                vec![choice("Generation 2", 2), choice("Generation 1", 1)],
                Some(0),
                window,
                cx,
            ),
            memory: NumberField::new(2048, (32, 1_048_576), 256, 1024, window, cx),
            memory_preset,
            dynamic_memory: true,
            processors: NumberField::new(
                logical_processors.clamp(1, 240),
                (1, 240),
                1,
                4,
                window,
                cx,
            ),
            disk_mode,
            disk_size: NumberField::new(127, (1, 65_536), 1, 10, window, cx),
            dynamic_disk: true,
            disk_path,
            custom_disk_path: false,
            existing_disk: text("Select an existing .vhdx / .vhd", window, cx),
            vhd_dir: String::new(),
            switch: choices(Vec::new(), None, window, cx),
            iso: text("Optional: an .iso to boot for OS install", window, cx),
            custom_location: false,
            location: text("", window, cx),
            _subscriptions: subscriptions,
        };
        this.load_defaults(window, cx);
        this
    }

    fn load_defaults(&self, window: &mut Window, cx: &mut Context<Self>) {
        let vms = app::vms(cx).clone();
        let task = cx.background_spawn(async move {
            let mut errors = Vec::new();
            let mut note = |e: anyhow::Error| {
                hyprv_core::log!("[new-vm] defaults: {e:#}");
                let message = format!("{e:#}");
                if !errors.contains(&message) {
                    errors.push(message);
                }
            };
            let switches = vms.get_virtual_switches().unwrap_or_else(|e| {
                note(e);
                Vec::new()
            });
            let mut folder = |result: anyhow::Result<String>| {
                result.unwrap_or_else(|e| {
                    note(e);
                    String::new()
                })
            };
            let vhd_dir = folder(vms.get_default_vhd_directory());
            let vm_dir = folder(vms.get_default_vm_directory());
            Defaults {
                switches,
                vhd_dir,
                vm_dir,
                errors,
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let defaults = task.await;
            _ = this.update_in(cx, |this, window, cx| {
                this.apply_defaults(defaults, window, cx);
            });
        })
        .detach();
    }

    fn apply_defaults(&mut self, defaults: Defaults, window: &mut Window, cx: &mut Context<Self>) {
        // Hyper-V's NAT switch is the best guess, then any switch, then none.
        let preferred = defaults
            .switches
            .iter()
            .position(|name| name.eq_ignore_ascii_case("Default Switch"))
            .map_or(usize::from(!defaults.switches.is_empty()), |at| at + 1);
        let items = std::iter::once(choice("(Not connected)", None))
            .chain(
                defaults
                    .switches
                    .into_iter()
                    .map(|name| choice(name.clone(), Some(name))),
            )
            .collect();
        self.switch.update(cx, |switch, cx| {
            switch.set_items(items, window, cx);
            switch.set_selected_index(Some(IndexPath::default().row(preferred)), window, cx);
        });
        self.location.update(cx, |location, cx| {
            if location.value().is_empty() {
                location.set_value(defaults.vm_dir, window, cx);
            }
        });
        self.vhd_dir = defaults.vhd_dir;
        self.derive_disk_path(window, cx);
        if !defaults.errors.is_empty() {
            self.problem = Some(Problem {
                title: "Can't read the host's defaults",
                message: defaults.errors.join("\n").into(),
            });
        }
        self.phase = Phase::Ready;
        cx.notify();
    }

    fn derive_disk_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.custom_disk_path {
            return;
        }
        let path = default_disk_path(&self.vhd_dir, &self.name.read(cx).value());
        self.disk_path.update(cx, |input, cx| {
            input.set_value(path.unwrap_or_default(), window, cx);
        });
    }

    /// Puts the picked path into `target`.
    fn fill(
        &self,
        target: &Entity<InputState>,
        picked: Task<Option<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = target.clone();
        cx.spawn_in(window, async move |this, cx| {
            let Some(path) = picked.await else { return };
            _ = this.update_in(cx, |this, window, cx| {
                if target == this.disk_path {
                    this.custom_disk_path = true;
                }
                target.update(cx, |input, cx| input.set_value(path, window, cx));
            });
        })
        .detach();
    }

    fn browse_new_disk(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut suggested = file_name(&self.name.read(cx).value());
        if !suggested.is_empty() {
            suggested.push_str(".vhdx");
        }
        let picked = dialogs::pick_new_file(
            "Create a virtual hard disk",
            ("Virtual hard disk (*.vhdx)", "*.vhdx"),
            "vhdx",
            suggested,
            window,
            cx,
        );
        self.fill(&self.disk_path, picked, window, cx);
    }

    fn browse_existing_disk(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = dialogs::pick_file(
            "Select a virtual hard disk",
            ("Virtual hard disk (*.vhdx;*.vhd)", "*.vhdx;*.vhd"),
            window,
            cx,
        );
        self.fill(&self.existing_disk, picked, window, cx);
    }

    fn browse_iso(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = dialogs::pick_file(
            "Select a disc image",
            ("Disc image (*.iso)", "*.iso"),
            window,
            cx,
        );
        self.fill(&self.iso, picked, window, cx);
    }

    fn browse_location(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = dialogs::pick_folder("Choose where to store the virtual machine", window, cx);
        self.fill(&self.location, picked, window, cx);
    }

    fn disk_mode(&self, cx: &App) -> NewVmDisk {
        let mode = self.disk_mode.read(cx).selected_value();
        mode.copied().unwrap_or_default()
    }

    /// Reads the form, or says what is missing from it.
    fn config(&self, cx: &App) -> Result<NewVmConfig, &'static str> {
        let text = |input: &Entity<InputState>| {
            let text = input.read(cx).value().trim().to_owned();
            (!text.is_empty()).then_some(text)
        };
        let name = text(&self.name).ok_or("Enter a name for the virtual machine.")?;
        let vm_storage_path = if self.custom_location {
            let folder = text(&self.location).ok_or(
                "Choose a folder for the virtual machine, or uncheck \"store in a different location\".",
            )?;
            Some(folder)
        } else {
            None
        };
        let disk_mode = self.disk_mode(cx);
        let mut disk_gb = 0;
        let vhd_path = match disk_mode {
            NewVmDisk::CreateNew => {
                disk_gb = self
                    .disk_size
                    .value(cx)
                    .ok_or("Enter a maximum size for the new virtual hard disk.")?;
                let path = text(&self.disk_path)
                    .or_else(|| default_disk_path(&self.vhd_dir, &name))
                    .ok_or("Choose a location for the new virtual hard disk.")?;
                Some(path)
            }
            NewVmDisk::UseExisting => {
                Some(text(&self.existing_disk).ok_or("Select an existing virtual hard disk.")?)
            }
            NewVmDisk::None => None,
        };
        Ok(NewVmConfig {
            name,
            generation: self
                .generation
                .read(cx)
                .selected_value()
                .copied()
                .unwrap_or(2),
            startup_memory_mb: self.memory.value(cx).unwrap_or(2048).into(),
            dynamic_memory: self.dynamic_memory,
            cpu_count: self.processors.value(cx).unwrap_or(1) as u16,
            disk_mode,
            vhd_path,
            new_vhd_size_bytes: u64::from(disk_gb) * BYTES_PER_GB,
            dynamic_vhd: self.dynamic_disk,
            switch_name: self.switch.read(cx).selected_value().cloned().flatten(),
            iso_path: text(&self.iso),
            vm_storage_path,
        })
    }

    fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.phase != Phase::Ready {
            return;
        }
        let config = match self.config(cx) {
            Ok(config) => config,
            Err(missing) => return self.fail(missing, cx),
        };
        self.problem = None;
        self.phase = Phase::Creating;
        dialogs::set_busy(true, window, cx);
        let previous_focus = window.focused(cx);
        self.focus.focus(window, cx);
        cx.notify();

        let vms = app::vms(cx).clone();
        let name = config.name.clone();
        let task = cx.background_spawn(async move {
            // Here because a path on an unreachable server takes long to fail.
            check_files(&config)?;
            let created = vms.create_vm(&config)?;
            if !vms.kick_poll_and_wait(APPEAR_TIMEOUT) {
                hyprv_core::log!("[new-vm] guid={} is not listed yet", created.guid);
            }
            anyhow::Ok(created)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            _ = this.update_in(cx, |this, window, cx| {
                dialogs::set_busy(false, window, cx);
                match result {
                    Ok(created) => finish(&name, created, window, cx),
                    Err(e) => {
                        hyprv_core::log!("[new-vm] {e:#}");
                        this.phase = Phase::Ready;
                        if let Some(focus) = previous_focus {
                            focus.focus(window, cx);
                        }
                        this.fail(format!("{e:#}"), cx);
                    }
                }
            });
        })
        .detach();
    }

    fn fail(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.problem = Some(Problem {
            title: "Can't create the VM",
            message: message.into(),
        });
        cx.notify();
    }

    fn submit(&mut self, _: &Submit, window: &mut Window, cx: &mut Context<Self>) {
        let typing = [
            &self.name,
            &self.memory.state,
            &self.processors.state,
            &self.disk_size.state,
            &self.disk_path,
            &self.existing_disk,
            &self.iso,
            &self.location,
        ]
        .into_iter()
        .any(|input| input.focus_handle(cx).is_focused(window));
        if typing || self.focus.is_focused(window) {
            self.create(window, cx);
        } else {
            // The focused button, check box or list takes the key.
            cx.propagate();
        }
    }

    fn path_row(
        &self,
        label: &'static str,
        input: &Entity<InputState>,
        button: (&'static str, &'static str),
        disabled: bool,
        browse: fn(&mut Self, &mut Window, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> Div {
        let (id, button_name) = button;
        let browse = Button::new(id)
            .small()
            .label("Browse...")
            .accessibility_label(button_name)
            .disabled(disabled)
            .on_click(cx.listener(move |this, _, window, cx| browse(this, window, cx)));
        ui::field(
            label,
            h_flex()
                .gap_1p5()
                .child(div().flex_1().min_w_0().child(line(input, label, disabled)))
                .child(browse),
            cx,
        )
    }

    fn form(&self, cx: &mut Context<Self>) -> Div {
        let off = self.phase == Phase::Creating;
        let secondary = theme::palette(cx).text_secondary;
        let title = |text: &'static str, cx: &App| ui::section_title(text, cx).px_0();
        let hint = |text: &'static str| {
            div()
                .text_size(px(11.))
                .line_height(px(15.))
                .text_color(secondary)
                .child(text)
        };

        let mut form = v_flex()
            .gap_1()
            .child(title("Name and generation", cx).pt_0())
            .child(ui::field("Name", line(&self.name, "Name", off), cx))
            .child(ui::field(
                "Generation",
                select(&self.generation, "Generation", NUMBER_WIDTH, off, ""),
                cx,
            ))
            .child(hint(
                "Generation 2 uses UEFI firmware with Secure Boot and suits modern 64-bit guests. Generation 1 uses legacy BIOS for older operating systems. This cannot be changed later.",
            ))
            .child(title("Memory and processor", cx))
            .child(ui::field(
                "Startup memory (MB)",
                h_flex()
                    .gap_2()
                    .child(self.memory.render("Startup memory (MB)", off))
                    .child(select(
                        &self.memory_preset,
                        "Startup memory preset",
                        px(100.),
                        off,
                        "Preset",
                    )),
                cx,
            ))
            .child(ui::field(
                "Dynamic memory",
                Checkbox::new("dynamic-memory")
                    .small()
                    .label("Let Hyper-V adjust memory automatically")
                    .checked(self.dynamic_memory)
                    .disabled(off)
                    .on_change(cx.listener(|this, on, _, cx| {
                        this.dynamic_memory = *on;
                        cx.notify();
                    })),
                cx,
            ))
            .child(ui::field(
                "Virtual processors",
                self.processors.render("Virtual processors", off),
                cx,
            ))
            .child(title("Storage", cx))
            .child(ui::field(
                "Hard disk",
                select(&self.disk_mode, "Hard disk", CHOICE_WIDTH, off, ""),
                cx,
            ));

        form = match self.disk_mode(cx) {
            NewVmDisk::CreateNew => form
                .child(ui::field(
                    "Maximum size (GB)",
                    self.disk_size.render("Maximum size (GB)", off),
                    cx,
                ))
                .child(ui::field(
                    "",
                    Checkbox::new("dynamic-disk")
                        .small()
                        .label("Dynamically expanding")
                        .checked(self.dynamic_disk)
                        .disabled(off)
                        .on_change(cx.listener(|this, on, _, cx| {
                            this.dynamic_disk = *on;
                            cx.notify();
                        })),
                    cx,
                ))
                .child(self.path_row(
                    "Location",
                    &self.disk_path,
                    ("browse-new-disk", "Browse for the new disk's location"),
                    off,
                    Self::browse_new_disk,
                    cx,
                )),
            NewVmDisk::UseExisting => form.child(self.path_row(
                "Virtual hard disk",
                &self.existing_disk,
                ("browse-existing-disk", "Browse for a virtual hard disk"),
                off,
                Self::browse_existing_disk,
                cx,
            )),
            NewVmDisk::None => form,
        };

        let loading = self.phase == Phase::Loading;
        form.child(title("Network", cx))
            .child(ui::field(
                "Connection",
                select(
                    &self.switch,
                    "Connection",
                    CHOICE_WIDTH,
                    off || loading,
                    "Loading...",
                ),
                cx,
            ))
            .child(title("Installation media", cx))
            .child(self.path_row(
                "Image file (ISO)",
                &self.iso,
                ("browse-iso", "Browse for an image file"),
                off,
                Self::browse_iso,
                cx,
            ))
            .child(hint(
                "Optional. The VM boots from this disc the first time it starts so you can install an operating system.",
            ))
            .child(title("Location", cx))
            .child(
                Checkbox::new("custom-location")
                    .small()
                    .label("Store the virtual machine in a different location")
                    .checked(self.custom_location)
                    .disabled(off)
                    .on_change(cx.listener(|this, on, _, cx| {
                        this.custom_location = *on;
                        cx.notify();
                    })),
            )
            .child(self.path_row(
                "Folder",
                &self.location,
                ("browse-location", "Browse for the virtual machine's folder"),
                off || !self.custom_location,
                Self::browse_location,
                cx,
            ))
            .child(hint(
                "By default the VM is stored in the host's configured folder. Checkpoints and the smart paging file are kept here too.",
            ))
    }
}

impl Render for NewVm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let creating = self.phase == Phase::Creating;
        let (dialog, critical) = {
            let p = theme::palette(cx);
            (p.dialog, p.critical)
        };
        let problem = self.problem.as_ref().map(|problem| {
            Alert::error("problem", problem.message.clone())
                .title(problem.title)
                .small()
                .flex_shrink_0()
                .text_size(BODY)
                .text_color(critical)
                .on_close(cx.listener(|this, _, _, cx| {
                    this.problem = None;
                    cx.notify();
                }))
        });
        // The form scrolls by itself so that a problem stays in view.
        let content = v_flex().size_full().gap_2().children(problem).child(
            div()
                .id("new-vm-form")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(self.form(cx)),
        );
        let create = Button::new("create")
            .primary()
            .label("Create")
            .disabled(self.phase != Phase::Ready)
            .on_click(cx.listener(|this, _, window, cx| this.create(window, cx)));
        let cancel = Button::new("cancel")
            .label("Cancel")
            .disabled(creating)
            .on_click(|_, window, cx| dialogs::close(window, cx));
        frame(
            content,
            [create.into_any_element(), cancel.into_any_element()],
            cx,
        )
        .relative()
        .track_focus(&self.focus)
        .on_action(cx.listener(Self::submit))
        .when(creating, |frame| {
            frame.child(
                v_flex()
                    .absolute()
                    .inset_0()
                    .occlude()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .bg(dialog.opacity(0.9))
                    .child(Spinner::new().large())
                    .child("Creating virtual machine..."),
            )
        })
    }
}

fn line(input: &Entity<InputState>, name: &'static str, disabled: bool) -> Input {
    Input::new(input)
        .small()
        .text_size(BODY)
        .aria_label(name)
        .disabled(disabled)
}

/// Opens the new VM's tab in place of the dialog, and lists what is left to fix.
fn finish(name: &str, created: CreatedVm, window: &mut Window, cx: &mut App) {
    let owner = dialogs::workspace_window(window.window_handle().window_id(), cx);
    workspace::open_vm(&created.guid, window, cx);
    dialogs::close(window, cx);
    if let Some(owner) = owner
        && !created.failures.is_empty()
    {
        // One paragraph for each; Hyper-V spreads a single error over several.
        let failures: Vec<String> = created
            .failures
            .iter()
            .map(|f| f.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        let message = format!(
            "The virtual machine was created, but not everything could be set up. You can finish in its settings.\n\n{}",
            failures.join("\n\n")
        );
        let title = format!("{name} needs attention");
        dialogs::notice_over(Sign::Warning, owner.handle, title, message, cx);
    }
}

fn check_files(config: &NewVmConfig) -> anyhow::Result<()> {
    if let Some(path) = &config.vhd_path {
        let exists = Path::new(path).exists();
        match config.disk_mode {
            NewVmDisk::CreateNew if exists => {
                anyhow::bail!(
                    "A file already exists at the chosen disk location. Pick another name."
                )
            }
            NewVmDisk::UseExisting if !exists => {
                anyhow::bail!("The selected virtual hard disk wasn't found.")
            }
            _ => {}
        }
    }
    if config
        .iso_path
        .as_ref()
        .is_some_and(|iso| !Path::new(iso).exists())
    {
        anyhow::bail!("The selected ISO image wasn't found.");
    }
    Ok(())
}

/// `name` without the characters Windows does not allow in a file name.
fn file_name(name: &str) -> String {
    name.replace(['\\', '/', ':', '*', '?', '"', '<', '>', '|'], "")
        .trim()
        .to_owned()
}

fn default_disk_path(dir: &str, name: &str) -> Option<String> {
    let file = file_name(name);
    if file.is_empty() || dir.is_empty() {
        return None;
    }
    let separator = if dir.ends_with(['\\', '/']) { "" } else { "\\" };
    Some(format!("{dir}{separator}{file}.vhdx"))
}
