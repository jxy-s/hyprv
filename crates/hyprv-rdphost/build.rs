//! Embeds the icon, the version information and the manifest.

#[path = "../resources.rs"]
mod resources;

fn main() {
    resources::embed(
        "resources/hyprv-rdphost.rc",
        &["resources/app.manifest", "../../src/resources/hyprv.ico"],
    );
    // The resource script has the manifest, and a second one would fail the link.
    println!("cargo::rustc-link-arg-bins=/MANIFEST:NO");
}
