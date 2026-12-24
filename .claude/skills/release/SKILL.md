---
name: release
description: Build and ship a hyprv release as a signed MSIX bundle (x64 + ARM64) distributed via an .appinstaller on GitHub Releases. Use this when cutting a version, packaging, signing, or attaching release assets.
---

# Release

hyprv ships as a signed MSIX bundle with an `.appinstaller` on GitHub Releases (`github.com/jxy-s/hyprv`). Installed copies update themselves from it.

1. Raise `version` under `[workspace.package]` in `Cargo.toml`. It must be higher than the last release's, or installed copies don't update. Nothing checks this for you: `gh release list --repo jxy-s/hyprv`.
2. Run the checks of the `verify` skill, the live tests included.
3. Build and sign:
   ```powershell
   cargo xtask package --sign
   ```
   It builds both architectures, bundles, signs, writes `dist/rust/` and prints the `gh release create` command. Without `--sign` you get a bundle that is good for inspection but doesn't install.
4. Try the bundle: install it over the previous release, check that settings and tabs are still there, open a VM.
5. **The maintainer publishes.** Both files are needed, under exactly these names: `hyprv.msixbundle` and `hyprv.appinstaller`. `--prerelease` keeps a test build away from installed copies.

- **Signing uses the maintainer's own `az login`** (role "Trusted Signing Certificate Profile Signer"). Never handle those credentials; ask them to sign in.
- Users install by downloading the `.appinstaller` and opening it.
- **Never change `Name`, `Publisher` or the application `Id`** in `packaging/AppxManifest.xml`. Windows would install a second app instead of upgrading.
- Prerequisites: Windows SDK, the Visual Studio C++ tools for x64 and ARM64, `rustup target add aarch64-pc-windows-msvc`.

| Concern | Where |
|---|---|
| Building, bundling, signing | `crates/xtask/src/package.rs` |
| Package manifest, tile images | `packaging/AppxManifest.xml`, `packaging/Assets/` |
| Updates | `packaging/hyprv.appinstaller.template` |
| Version shown in Explorer | `crates/resources.rs`, from `Cargo.toml` |

Background: gotchas #51 to #53, #62 and #63.
