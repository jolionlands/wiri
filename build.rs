//! Tiny build script that injects two environment variables:
//!
//! * `WIRI_GIT_HASH` — short git commit hash for the version string in
//!   `wiri-ctl --version`.  Empty / unset if git is unavailable.
//! * `WIRI_BUILD_DATE` — ISO-ish build date (YYYY-MM-DD).
//!
//! It also re-runs on every build (cheap) so the version reflects the latest
//! commit without forcing a clean rebuild.
//!
//! On Windows it also embeds the manifest, the application icon and the
//! version info in every binary.

use std::process::Command;

fn main() {
    // Re-run when git state changes. .git/HEAD covers branch switches; the
    // reflog at .git/logs/HEAD is appended on every commit/reset, so watching
    // it catches new commits that don't change which ref HEAD points to.
    // A linked worktree has a .git file, not a .git directory. Resolve both
    // per-worktree and common ref paths so all three binaries share this build.
    for git_path in ["HEAD", "logs/HEAD"] {
        if let Ok(output) = Command::new("git")
            .args(["rev-parse", "--git-path", git_path])
            .output()
        {
            if output.status.success() {
                println!(
                    "cargo:rerun-if-changed={}",
                    String::from_utf8_lossy(&output.stdout).trim()
                );
            }
        }
    }
    if let Ok(output) = Command::new("git")
        .args(["symbolic-ref", "-q", "HEAD"])
        .output()
    {
        if output.status.success() {
            if let Ok(path) = Command::new("git")
                .args([
                    "rev-parse",
                    "--git-path",
                    String::from_utf8_lossy(&output.stdout).trim(),
                ])
                .output()
            {
                if path.status.success() {
                    println!(
                        "cargo:rerun-if-changed={}",
                        String::from_utf8_lossy(&path.stdout).trim()
                    );
                }
            }
        }
    }
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=resources/wiri.manifest");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_icon_and_version();
    }
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let manifest = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap())
            .join("resources/wiri.manifest");
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
            manifest.display()
        );
    }

    // ---- WIRI_GIT_HASH --------------------------------------------------
    let hash = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .and_then(|o| {
            if o.status.success() {
                Some(o.stdout)
            } else {
                None
            }
        })
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .unwrap_or_default();
    println!("cargo:rustc-env=WIRI_GIT_HASH={}", hash);

    // ---- WIRI_BUILD_DATE ------------------------------------------------
    // Use SystemTime; format YYYY-MM-DD without any extra crates.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (y, m, d) = days_to_ymd((secs / 86400) as i64);
    println!("cargo:rustc-env=WIRI_BUILD_DATE={:04}-{:02}-{:02}", y, m, d);
}

/// Every binary and the name Windows shows for it (`FileDescription`): Task Manager, the
/// firewall prompt and the file's Properties use it.  One shared resource would name all three
/// "wiri", and a person ending a hung Wiri in Task Manager could not tell it from Settings.
const BINARIES: [(&str, &str); 3] = [
    ("wiri", "Wiri"),
    ("wiri-ctl", "Wiri command-line client"),
    ("wiri-settings", "Wiri Settings"),
];

/// Compile icon resource 1 and the version info from Cargo.toml into each binary, with that
/// binary's own name.  A failure stops the build, so no binary ships with a blank icon.
fn embed_icon_and_version() {
    println!("cargo:rerun-if-changed=resources/wiri.ico");
    for (binary, description) in BINARIES {
        let original_filename = format!("{binary}.exe");
        let mut res = winresource::WindowsResource::new();
        res.set_icon("resources/wiri.ico")
            .set("ProductName", "Wiri")
            .set("FileDescription", description)
            .set("InternalName", binary)
            .set("OriginalFilename", &original_filename)
            .set("CompanyName", "Wiri contributors")
            .set("LegalCopyright", "Copyright (c) 2026 jolionlands")
            .set("Comments", "https://github.com/jolionlands/wiri");
        // Per binary, never `compile()` as well: both would link icon 1 into the same binary.
        if let Err(e) = res.compile_for(binary) {
            panic!("compiling the Windows resources for {binary} (resources/wiri.ico) failed: {e}");
        }
    }
}

/// Convert a Unix day count (days since 1970-01-01) to (year, month, day).
/// Uses Howard Hinnant's "civil_from_days" algorithm — correct for any era.
fn days_to_ymd(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m, d)
}
