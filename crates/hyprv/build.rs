//! Embeds the icon and the version information. GPUI embeds the application manifest,
//! PerMonitorV2 included; a second one would fail the link.

#[path = "../resources.rs"]
mod resources;

fn main() {
    resources::embed("resources/hyprv.rc", &["../../src/resources/hyprv.ico"]);
}
