//! Embeds a resource script. Shared by the build scripts of the programs.

use std::{env, fs, path::PathBuf, process::Command};

/// Compiles `script` and links it into the program. `VERSION` and `VERSION_STRING` in its
/// `version.h` come from the crate. `inputs` are the files the script includes.
pub fn embed(script: &str, inputs: &[&str]) {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=../resources.rs");
    println!("cargo::rerun-if-changed={script}");
    for input in inputs {
        println!("cargo::rerun-if-changed={input}");
    }

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let part = |name: &str| env::var(format!("CARGO_PKG_VERSION_{name}")).unwrap();
    let (major, minor, patch) = (part("MAJOR"), part("MINOR"), part("PATCH"));
    fs::write(
        out.join("version.h"),
        format!(
            "#define VERSION {major},{minor},{patch},0\n\
             #define VERSION_STRING \"{major}.{minor}.{patch}.0\"\n"
        ),
    )
    .unwrap();

    let resource = out.join("resources.res");
    let rc = resource_compiler();
    let output = Command::new(&rc)
        .arg("/nologo")
        .arg("/i")
        .arg(&out)
        .arg("/fo")
        .arg(&resource)
        .arg(script)
        .output()
        .unwrap_or_else(|e| panic!("couldn't run {}: {e}", rc.display()));
    assert!(
        output.status.success(),
        "rc.exe failed:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    println!("cargo::rustc-link-arg-bins={}", resource.display());
}

/// `rc.exe` of the newest installed Windows SDK. It is on `PATH` only in a developer prompt.
fn resource_compiler() -> PathBuf {
    let host = if env::var("HOST").unwrap().starts_with("aarch64") {
        "arm64"
    } else {
        "x64"
    };
    let query = Command::new("reg")
        .args([
            "query",
            r"HKLM\SOFTWARE\Microsoft\Windows Kits\Installed Roots",
            "/v",
            "KitsRoot10",
            "/reg:32",
        ])
        .output()
        .expect("couldn't run reg.exe");
    let text = String::from_utf8_lossy(&query.stdout);
    let root = text
        .split_once("REG_SZ")
        .expect("the Windows SDK is not installed")
        .1
        .trim();
    fs::read_dir(PathBuf::from(root).join("bin"))
        .expect("the Windows SDK has no bin folder")
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            let version: Vec<u32> = name.split('.').map_while(|n| n.parse().ok()).collect();
            let rc = entry.path().join(host).join("rc.exe");
            (version.len() == 4 && rc.is_file()).then_some((version, rc))
        })
        .max()
        .expect("the Windows SDK has no rc.exe")
        .1
}
