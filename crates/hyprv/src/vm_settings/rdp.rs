//! How this program connects to the VM. Nothing here reaches Hyper-V.

use gpui_kit::{component::v_flex, prelude::*, *};
use hyprv_core::settings::{AudioMode, RdpOptions};

use super::{
    VmSettings,
    controls::{checkbox, hint, line, switch},
};
use crate::ui;

const LABEL: f32 = 220.;
const AUDIO: [(AudioMode, &str); 3] = [
    (AudioMode::Redirect, "Play on this computer"),
    (AudioMode::PlayOnServer, "Play on the VM"),
    (AudioMode::None, "Mute (no audio)"),
];
const COLOR_DEPTHS: [u16; 3] = [16, 24, 32];
const SCALES: [u16; 6] = [0, 100, 125, 150, 175, 200];
const SIZES: [(u16, u16); 8] = [
    (800, 600),
    (1024, 768),
    (1280, 720),
    (1280, 1024),
    (1366, 768),
    (1600, 900),
    (1920, 1080),
    (2560, 1440),
];

type Flag = fn(&mut RdpOptions) -> &mut bool;
/// Setting, label of the box, and the option.
const FLAGS: [(&str, &str, Flag); 6] = [
    (
        "Microphone capture",
        "Send local microphone audio to the VM",
        |o| &mut o.audio_capture_redirect,
    ),
    ("Clipboard", "Share clipboard with the VM", |o| {
        &mut o.redirect_clipboard
    }),
    ("Drives", "Share local drives with the VM", |o| {
        &mut o.redirect_drives
    }),
    ("Devices", "Share USB / Plug-and-Play devices", |o| {
        &mut o.redirect_devices
    }),
    ("Smart cards", "Share smart cards", |o| {
        &mut o.redirect_smart_cards
    }),
    ("Ports", "Share serial / parallel ports", |o| {
        &mut o.redirect_ports
    }),
];

impl VmSettings {
    pub(super) fn remote_desktop(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let custom = self.edited.rdp.custom;
        let mut options = self.edited.rdp.options;
        let audio = self.choice(
            "rdp-audio",
            "Audio playback",
            AUDIO.map(|(_, name)| name.into()).into(),
            AUDIO
                .iter()
                .position(|(mode, _)| *mode == options.audio_mode),
            |s, index| s.edited.rdp.options.audio_mode = AUDIO[index].0,
            window,
            cx,
        );
        let depth = self.choice(
            "rdp-depth",
            "Color depth",
            COLOR_DEPTHS.map(|bits| format!("{bits} bpp").into()).into(),
            COLOR_DEPTHS
                .iter()
                .position(|bits| *bits == options.color_depth)
                .or(Some(2)),
            |s, index| s.edited.rdp.options.color_depth = COLOR_DEPTHS[index],
            window,
            cx,
        );
        let scale_name = |percent| match percent {
            0 => "Auto".into(),
            percent => format!("{percent}%").into(),
        };
        let scale = self.choice(
            "rdp-scale",
            "Display scale",
            SCALES.map(scale_name).into(),
            SCALES
                .iter()
                .position(|percent| *percent == options.dpi_scale_override_percent)
                .or(Some(0)),
            |s, index| s.edited.rdp.options.dpi_scale_override_percent = SCALES[index],
            window,
            cx,
        );
        let current = (
            options.initial_desktop_width,
            options.initial_desktop_height,
        );
        let size = self.choice(
            "rdp-size",
            "Initial size",
            SIZES.map(|(w, h)| format!("{w} x {h}").into()).into(),
            SIZES.iter().position(|size| *size == current).or(Some(1)),
            |s, index| {
                let options = &mut s.edited.rdp.options;
                (
                    options.initial_desktop_width,
                    options.initial_desktop_height,
                ) = SIZES[index];
            },
            window,
            cx,
        );
        let flags = FLAGS.map(|(setting, label, flag)| {
            line(
                setting,
                LABEL,
                checkbox(
                    setting,
                    label,
                    *flag(&mut options),
                    custom,
                    move |s, on| *flag(&mut s.edited.rdp.options) = on,
                    cx,
                ),
            )
        });
        v_flex()
            .gap_1()
            .child(hint(
                "Overrides for this session. Defaults come from Settings \u{2192} Remote \
                 Desktop. Saving reconnects an open session for this VM so the changes apply \
                 right away.",
                cx,
            ))
            .child(line(
                "Use app defaults",
                LABEL,
                switch(
                    "rdp-defaults",
                    "Use app defaults",
                    !custom,
                    true,
                    |s, on| s.edited.rdp.custom = !on,
                    cx,
                ),
            ))
            .child(line(
                "Audio playback",
                LABEL,
                div().w(px(240.)).child(audio.disabled(!custom)),
            ))
            .children(flags)
            .child(line(
                "Color depth",
                LABEL,
                div().w(px(180.)).child(depth.disabled(!custom)),
            ))
            .child(line(
                "Display scale",
                LABEL,
                div().w(px(180.)).child(scale.disabled(!custom)),
            ))
            .child(line(
                "Initial size",
                LABEL,
                div()
                    .id("rdp-size-tip")
                    .w(px(180.))
                    .tooltip(ui::text_tooltip(
                        "Applies to basic-session guests; enhanced sessions fit the tab window.",
                    ))
                    .child(size.disabled(!custom)),
            ))
    }
}
