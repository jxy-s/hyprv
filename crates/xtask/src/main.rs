//! Developer tasks, run as `cargo xtask <task>`.

mod package;
#[path = "../../sdk.rs"]
mod sdk;

use std::{env, process};

use anyhow::{Result, bail};

const USAGE: &str = "\
cargo xtask package [options]

Builds hyprv for x64 and ARM64 and writes dist/rust/hyprv.msixbundle and
dist/rust/hyprv.appinstaller. Publishes nothing. The version is the workspace's.

  --sign                Sign with Azure Trusted Signing. Needs `az login` with the
                        \"Trusted Signing Certificate Profile Signer\" role. An unsigned
                        bundle does not install.
  --tag <tag>           Release the .appinstaller points at. Default: v<version>
  --endpoint <url>      Signing endpoint, account and certificate profile, for a fork
  --account <name>
  --profile <name>

Needs the Windows SDK, the Visual Studio C++ tools for x64 and ARM64, and
`rustup target add aarch64-pc-windows-msvc`.";

fn main() {
    if let Err(e) = run(env::args().skip(1)) {
        eprintln!("error: {e:#}");
        process::exit(1);
    }
}

fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    match args.next().as_deref() {
        Some("package") => package::run(package::Options::parse(args)?),
        None | Some("help" | "--help" | "-h") => {
            println!("{USAGE}");
            Ok(())
        }
        Some(other) => bail!("unknown task {other:?}\n\n{USAGE}"),
    }
}
