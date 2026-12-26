//! A tray restart is a graceful quit with a successor, never a hang recovery.
//! Use inherited pipes for a one-shot layout transfer. A second launch, even
//! on the same IPC pipe, cannot pick up a stale snapshot from disk.

pub use wiri::layout::engine::restart::Layout;

use anyhow::{ensure, Context, Result};
use std::ffi::OsString;
use std::io::Write;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    OpenProcess, WaitForSingleObject, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
    PROCESS_SYNCHRONIZE,
};

const PARENT: &str = "WIRI_RESTART_PARENT";
const READY: u8 = 1;

fn replacement(exe: &Path, config: &Path, verbose: bool) -> Command {
    let mut command = Command::new(exe);
    // The active file can differ from both the original CLI and WIRI_CONFIG
    // after load-config-file. Keep the path intact, including spaces.
    let mut path = OsString::from("--config=");
    path.push(config);
    command.arg(path).arg("--no-autostart");
    if verbose {
        command.arg("--verbose");
    }
    command
        .env(PARENT, std::process::id().to_string())
        .creation_flags((CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP).0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

pub async fn start(config: &Path, verbose: bool, layout: &Layout) -> Result<u32> {
    let mut command = replacement(&std::env::current_exe()?, config, verbose);
    let payload = serde_json::to_vec(layout)?;
    let mut child = command.spawn().context("launching the replacement")?;
    let exchange = async {
        let mut input = child.stdin.take().context("no restart input pipe")?;
        input.write_all(&payload).await?;
        drop(input);
        let mut output = child.stdout.take().context("no restart reply pipe")?;
        ensure!(output.read_u8().await? == READY, "unexpected restart reply");
        child.id().context("replacement exited")
    };
    let result = tokio::time::timeout(Duration::from_secs(10), exchange)
        .await
        .context("replacement did not respond in time")
        .and_then(|r| r);
    if result.is_err() {
        // Only our own child, still waiting for us to exit, may be cancelled.
        let _ = child.start_kill();
    }
    result
}

/// Acknowledge only after the layout decoded and we hold a handle to the
/// exact parent. A timeout must never fall through to the hung-instance path.
pub fn receive() -> Result<Option<Layout>> {
    let Some(parent) = std::env::var_os(PARENT) else {
        return Ok(None);
    };
    // No startup child or later watchdog launch should wait for this PID.
    std::env::remove_var(PARENT);
    let pid = parent.to_string_lossy().parse::<u32>()?;
    let layout: Layout = serde_json::from_reader(std::io::stdin().lock())?;
    // SAFETY: OpenProcess returns a fresh, non-inheritable handle on success.
    // OwnedHandle closes it once on every return path. We only ask to wait.
    let process = unsafe {
        let handle = OpenProcess(PROCESS_SYNCHRONIZE, false, pid)?;
        OwnedHandle::from_raw_handle(handle.0)
    };
    {
        let mut reply = std::io::stdout().lock();
        reply.write_all(&[READY])?;
        reply.flush()?;
    }
    // SAFETY: process owns this handle until after the bounded wait.
    let status = unsafe { WaitForSingleObject(HANDLE(process.as_raw_handle()), 30_000) };
    ensure!(
        status == WAIT_OBJECT_0,
        "waiting for Wiri pid {pid}: {status:?}"
    );
    Ok(Some(layout))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn restart_uses_the_active_path_and_never_spawns_startup_programs_again() {
        let path = Path::new(r"C:\Wiri test\設定 file.kdl");
        for verbose in [true, false] {
            let command = replacement(Path::new("wiri.exe"), path, verbose);
            let args =
                std::iter::once(command.as_std().get_program()).chain(command.as_std().get_args());
            let parsed = crate::Args::try_parse_from(args).unwrap();
            assert_eq!(parsed.config.as_deref(), Some(path));
            assert_eq!(parsed.verbose, verbose);
            assert!(parsed.no_autostart);
            assert!(!parsed.no_tray);
        }
    }
}
