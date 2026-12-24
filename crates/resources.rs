//! Embeds a resource script. Shared by the build scripts of the programs.

use std::{env, fs, path::PathBuf, process::Command};

#[path = "sdk.rs"]
mod sdk;

/// Compiles `script` and links it into the program. `VERSION` and `VERSION_STRING` in its
/// `version.h` come from the crate. `inputs` are the files the script includes.
pub fn embed(script: &str, inputs: &[&str]) {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=../resources.rs");
    println!("cargo::rerun-if-changed=../sdk.rs");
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
    let host = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    let rc = sdk::tool(host, "rc.exe").expect("the Windows SDK is not installed");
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
