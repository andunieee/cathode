use std::path::Path;
use std::process::Command;

fn main() {
    // The version comes from the git tag (CI passes CATHODE_VERSION explicitly
    // for builds without .git, such as the Flatpak sandbox).
    let version = std::env::var("CATHODE_VERSION")
        .ok()
        .filter(|version| !version.is_empty())
        .or_else(git_version)
        .unwrap_or_else(|| "0.0.0".to_string());

    println!("cargo:rustc-env=CATHODE_VERSION={version}");
    println!("cargo:rerun-if-env-changed=CATHODE_VERSION");
    watch_git_refs();

    // Embed the icon in the Windows executable (taskbar, shortcuts, Explorer).
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=packaging/windows/cathode.rc");
        println!("cargo:rerun-if-changed=packaging/windows/cathode.ico");
        embed_resource::compile("packaging/windows/cathode.rc", embed_resource::NONE)
            .manifest_optional()
            .unwrap();
    }
}

fn git_version() -> Option<String> {
    let output = Command::new("git")
        .args(["describe", "--tags", "--always", "--dirty"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let version = String::from_utf8(output.stdout).ok()?;
    let version = version.trim();
    Some(version.strip_prefix('v').unwrap_or(version).to_string())
}

/// Rebuild when the checked-out tag or commit changes.
fn watch_git_refs() {
    let output = match Command::new("git")
        .args(["rev-parse", "--git-dir", "--git-common-dir"])
        .output()
    {
        Ok(output) if output.status.success() => output,
        _ => return,
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut dirs = stdout.lines();
    let git_dir = dirs.next().unwrap_or_default();
    let common_dir = dirs.next().unwrap_or(git_dir);

    for path in [
        format!("{git_dir}/HEAD"),
        format!("{common_dir}/packed-refs"),
        format!("{common_dir}/refs/tags"),
    ] {
        if Path::new(&path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }
}
