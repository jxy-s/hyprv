//! Builds the MSIX bundle and its `.appinstaller`.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context as _, Result, bail, ensure};

use crate::sdk;

/// Package architecture and compiler target.
const ARCHES: [(&str, &str); 2] = [
    ("x64", "x86_64-pc-windows-msvc"),
    ("arm64", "aarch64-pc-windows-msvc"),
];
const PROGRAMS: [&str; 2] = ["hyprv", "hyprv-rdphost"];
const SIGNING_CLIENT: &str = "1.0.95";

#[derive(Debug, PartialEq)]
pub struct Options {
    sign: bool,
    tag: Option<String>,
    endpoint: String,
    account: String,
    profile: String,
}

impl Options {
    pub fn parse(mut args: impl Iterator<Item = String>) -> Result<Self> {
        // The maintainer's identifiers. They are not secret.
        let mut options = Self {
            sign: false,
            tag: None,
            endpoint: "https://cus.codesigning.azure.net/".into(),
            account: "jxy-s".into(),
            profile: "Individual".into(),
        };
        while let Some(arg) = args.next() {
            let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
            match arg.as_str() {
                "--sign" => options.sign = true,
                "--tag" => options.tag = Some(value()?),
                "--endpoint" => options.endpoint = value()?,
                "--account" => options.account = value()?,
                "--profile" => options.profile = value()?,
                _ => bail!("unknown option {arg:?}"),
            }
        }
        Ok(options)
    }
}

pub fn run(options: Options) -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the workspace moved")?;
    let packaging = root.join("packaging");
    let version = version(root)?;
    let tag = options.tag.clone().unwrap_or(format!("v{version}"));
    // Every tool runs on x64, also emulated: the signing client is x64 only.
    let tool = |name: &str| {
        sdk::tool("x64", name).with_context(|| format!("the Windows SDK has no {name}"))
    };
    let (makepri, makeappx, signtool) = (
        tool("makepri.exe")?,
        tool("makeappx.exe")?,
        tool("signtool.exe")?,
    );

    let target = env::var_os("CARGO_TARGET_DIR").map_or(root.join("target"), |dir| root.join(dir));
    for (arch, triple) in ARCHES {
        step(&format!("Building {arch}"));
        build(root, triple)?;
    }

    let dist = root.join("dist").join("rust");
    if dist.exists() {
        fs::remove_dir_all(&dist).context("could not clear dist/rust")?;
    }
    let packages = dist.join("obj").join("packages");
    fs::create_dir_all(&packages)?;
    let manifest = fs::read_to_string(packaging.join("AppxManifest.xml"))?;
    for (arch, triple) in ARCHES {
        step(&format!("Packing {arch}"));
        let stage = dist.join("obj").join(format!("stage-{arch}"));
        copy_folder(
            &root.join("src").join("package").join("Assets"),
            &stage.join("Assets"),
        )?;
        let staged_manifest = stage.join("AppxManifest.xml");
        let text = fill(&manifest, &[("VERSION", &version), ("ARCH", arch)])?;
        fs::write(&staged_manifest, text)?;
        quiet(
            Command::new(&makepri)
                .args(["new", "/o", "/pr"])
                .arg(&stage)
                .arg("/cf")
                .arg(packaging.join("priconfig.xml"))
                .arg("/mn")
                .arg(&staged_manifest)
                .arg("/of")
                .arg(stage.join("resources.pri")),
        )?;
        for program in PROGRAMS {
            let file = format!("{program}.exe");
            fs::copy(
                target.join(triple).join("release").join(&file),
                stage.join(&file),
            )
            .with_context(|| format!("could not copy {file}"))?;
        }
        quiet(
            Command::new(&makeappx)
                .args(["pack", "/o", "/d"])
                .arg(&stage)
                .arg("/p")
                .arg(packages.join(format!("hyprv-{arch}.msix"))),
        )?;
    }

    step("Bundling");
    let bundle = dist.join("hyprv.msixbundle");
    quiet(
        Command::new(&makeappx)
            .args(["bundle", "/o", "/bv", &version, "/d"])
            .arg(&packages)
            .arg("/p")
            .arg(&bundle),
    )?;
    if options.sign {
        step("Signing with Azure Trusted Signing");
        sign(root, &signtool, &bundle, &options)?;
    }

    let template = fs::read_to_string(packaging.join("hyprv.appinstaller.template"))?;
    let publisher = identity(&manifest, "Publisher")?;
    let installer = fill(
        &template,
        &[
            ("VERSION", &version),
            ("TAG", &tag),
            ("PUBLISHER", publisher),
        ],
    )?;
    fs::write(dist.join("hyprv.appinstaller"), installer)?;

    let kind = if options.sign { "Signed" } else { "Unsigned" };
    step(&format!("{kind} bundle {version}: {}", bundle.display()));
    if options.sign {
        println!(
            "Publish both files under these names (--prerelease keeps a test build out of \
             latest/download):\n  gh release create {tag} dist/rust/hyprv.msixbundle \
             dist/rust/hyprv.appinstaller --repo jxy-s/hyprv --title \"hyprv {version}\" \
             --generate-notes"
        );
    }
    Ok(())
}

/// The workspace version in the four-part form packages use.
fn version(root: &Path) -> Result<String> {
    let version = env!("CARGO_PKG_VERSION");
    ensure!(
        env!("CARGO_PKG_VERSION_PRE").is_empty(),
        "a package version can't have a suffix: {version}"
    );
    let version = format!("{version}.0");
    let path = root
        .join("src")
        .join("package")
        .join("Package.appxmanifest");
    let manifest = fs::read_to_string(&path).context("could not read Package.appxmanifest")?;
    let released = identity(&manifest, "Version")?;
    ensure!(
        parts(&version)? > parts(released)?,
        "{version} would not upgrade {released}. Raise the version in Cargo.toml"
    );
    Ok(version)
}

fn parts(version: &str) -> Result<Vec<u16>> {
    version
        .split('.')
        .map(|part| part.parse())
        .collect::<Result<_, _>>()
        .with_context(|| format!("not a package version: {version}"))
}

/// An attribute of the manifest's `Identity` element.
fn identity<'a>(manifest: &'a str, attribute: &str) -> Result<&'a str> {
    let find = || {
        let element = manifest.split_once("<Identity")?.1.split_once('>')?.0;
        let value = element.split_once(&format!(" {attribute}=\""))?.1;
        Some(value.split_once('"')?.0)
    };
    find().with_context(|| format!("the manifest has no Identity {attribute}"))
}

/// Replaces every `{NAME}`. The first comment explains the template and is dropped.
fn fill(template: &str, values: &[(&str, &str)]) -> Result<String> {
    let (head, rest) = template
        .split_once("<!--")
        .context("a template starts with a comment")?;
    let (_, body) = rest.split_once("-->").context("unclosed comment")?;
    let mut text = format!("{head}{}", body.trim_start());
    for (name, value) in values {
        text = text.replace(&format!("{{{name}}}"), value);
    }
    let left = text.split('{').skip(1).find_map(|rest| {
        let name = rest.split_once('}')?.0;
        let placeholder = !name.is_empty() && name.bytes().all(|b| b.is_ascii_uppercase());
        placeholder.then_some(name)
    });
    match left {
        Some(name) => bail!("nothing fills in {{{name}}}"),
        None => Ok(text),
    }
}

/// The CRT is linked statically because the package depends on no runtime package.
fn build(root: &Path, triple: &str) -> Result<()> {
    let flags = format!(
        "CARGO_TARGET_{}_RUSTFLAGS",
        triple.to_uppercase().replace('-', "_")
    );
    let mut cargo = Command::new(env::var_os("CARGO").unwrap_or("cargo".into()));
    cargo
        .current_dir(root)
        .env(flags, "-C target-feature=+crt-static")
        .args(["build", "--release", "--target", triple]);
    for program in PROGRAMS {
        cargo.args(["--package", program]);
    }
    ensure!(cargo.status()?.success(), "the build for {triple} failed");
    Ok(())
}

fn sign(root: &Path, signtool: &Path, bundle: &Path, options: &Options) -> Result<()> {
    let tools = root.join("dist").join(".tools");
    let client = signing_client(&tools)?;
    let account = tools.join("trusted-signing-metadata.json");
    let metadata = serde_json::json!({
        "Endpoint": options.endpoint,
        "CodeSigningAccountName": options.account,
        "CertificateProfileName": options.profile,
    });
    fs::write(&account, metadata.to_string())?;
    let mut command = Command::new(signtool);
    // The client gets its token from az.
    let az = r"C:\Program Files\Microsoft SDKs\Azure\CLI2\wbin";
    let path = env::var_os("PATH").unwrap_or_default();
    let path = env::join_paths(env::split_paths(&path).chain([PathBuf::from(az)]))?;
    command
        .env("PATH", path)
        .args(["sign", "/v", "/fd", "SHA256", "/td", "SHA256"])
        .args(["/tr", "http://timestamp.acs.microsoft.com", "/dlib"])
        .arg(client)
        .arg("/dmdf")
        .arg(account)
        .arg(bundle);
    quiet(&mut command).with_context(|| {
        format!(
            "signing failed. Is `az login` done, with the \"Trusted Signing Certificate Profile \
             Signer\" role on {:?}?",
            options.account
        )
    })
}

/// signtool's plug-in for Trusted Signing, downloaded once.
fn signing_client(tools: &Path) -> Result<PathBuf> {
    let folder = tools.join(format!("tsc-{SIGNING_CLIENT}"));
    let client = folder
        .join("bin")
        .join("x64")
        .join("Azure.CodeSigning.Dlib.dll");
    if client.is_file() {
        return Ok(client);
    }
    step("Downloading the Trusted Signing client");
    let system =
        PathBuf::from(env::var_os("SystemRoot").context("no SystemRoot")?).join("System32");
    let name = "microsoft.trusted.signing.client";
    let archive = tools.join(format!("tsc.{SIGNING_CLIENT}.zip"));
    fs::create_dir_all(&folder)?;
    quiet(
        Command::new(system.join("curl.exe"))
            .args(["--fail", "--silent", "--show-error", "--location"])
            .args(["--proto", "=https", "--output"])
            .arg(&archive)
            .arg(format!(
                "https://api.nuget.org/v3-flatcontainer/{name}/{SIGNING_CLIENT}/{name}.{SIGNING_CLIENT}.nupkg"
            )),
    )?;
    quiet(
        Command::new(system.join("tar.exe"))
            .arg("-xf")
            .arg(&archive)
            .arg("-C")
            .arg(&folder),
    )?;
    ensure!(client.is_file(), "the signing client has no {client:?}");
    Ok(client)
}

/// Runs a chatty tool and shows its output only when it fails.
fn quiet(command: &mut Command) -> Result<()> {
    let name = Path::new(command.get_program())
        .file_name()
        .unwrap_or_default()
        .display()
        .to_string();
    let output = command
        .output()
        .with_context(|| format!("could not run {name}"))?;
    if !output.status.success() {
        eprint!("{}", String::from_utf8_lossy(&output.stdout));
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        bail!("{name} failed: {}", output.status);
    }
    Ok(())
}

fn copy_folder(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from).with_context(|| format!("could not read {from:?}"))? {
        let entry = entry?;
        let to = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_folder(&entry.path(), &to)?;
        } else {
            fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

fn step(text: &str) {
    println!("==> {text}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_template_is_filled_completely() {
        let template = "<?xml?>\n<!-- {A} is explained here -->\n<x a=\"{A}\" b=\"{lower}\" />";
        assert_eq!(
            fill(template, &[("A", "1")]).unwrap(),
            "<?xml?>\n<x a=\"1\" b=\"{lower}\" />"
        );
        assert!(fill(template, &[("B", "1")]).is_err());
    }

    #[test]
    fn identity_reads_only_its_element() {
        let manifest = "<?xml version=\"9\"?><Identity\n  Name=\"n\"\n  Version=\"1.2.3.4\" />";
        assert_eq!(identity(manifest, "Version").unwrap(), "1.2.3.4");
        assert!(identity(manifest, "Publisher").is_err());
    }

    #[test]
    fn versions_compare_by_number() {
        assert!(parts("1.10.0.0").unwrap() > parts("1.9.0.1").unwrap());
        assert!(parts("1.x").is_err());
    }

    #[test]
    fn options_need_their_values() {
        let parse = |args: &[&str]| Options::parse(args.iter().map(|a| a.to_string()));
        assert!(!parse(&[]).unwrap().sign);
        let options = parse(&["--sign", "--tag", "v1"]).unwrap();
        assert!(options.sign);
        assert_eq!(options.tag.as_deref(), Some("v1"));
        assert!(parse(&["--tag"]).is_err());
        assert!(parse(&["--signed"]).is_err());
    }
}
