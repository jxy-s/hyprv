//! Finds the tools of the Windows SDK. They are on `PATH` only in a developer prompt.

use std::{fs, path::PathBuf, process::Command};

/// `name` from the newest installed SDK that has it. `arch` is the kind of PC it runs on.
pub fn tool(arch: &str, name: &str) -> Option<PathBuf> {
    let query = Command::new("reg")
        .args([
            "query",
            r"HKLM\SOFTWARE\Microsoft\Windows Kits\Installed Roots",
            "/v",
            "KitsRoot10",
            "/reg:32",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&query.stdout);
    let root = text.split_once("REG_SZ")?.1.trim();
    fs::read_dir(PathBuf::from(root).join("bin"))
        .ok()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let folder = entry.file_name().into_string().ok()?;
            let version: Vec<u32> = folder.split('.').map_while(|n| n.parse().ok()).collect();
            let tool = entry.path().join(arch).join(name);
            (version.len() == 4 && tool.is_file()).then_some((version, tool))
        })
        .max()
        .map(|(_, tool)| tool)
}
