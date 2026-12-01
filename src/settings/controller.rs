use crate::ipc::IpcMessage;
use anyhow::{anyhow, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeIdentity {
    pub pid: u32,
    pub version: String,
    pub config_path: PathBuf,
    pub executable: PathBuf,
    pub config_failed: bool,
    pub config_error: Option<String>,
    #[serde(default)]
    pub config_revision: u64,
}

pub fn normalized_path(path: &Path) -> String {
    let full = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    full.to_string_lossy()
        .trim_start_matches(r"\\?\")
        .replace('/', "\\")
        .to_lowercase()
}

pub fn verify_identity(identity: &RuntimeIdentity, config: &Path, version: &str) -> Result<()> {
    ensure!(
        identity.pid != 0 && !identity.executable.as_os_str().is_empty(),
        "The running instance did not provide a valid process identity."
    );
    ensure!(identity.version == version, "The running manager is {} while Settings is {version}. Exit that manager normally, then start the matching Wiri build.", identity.version);
    ensure!(normalized_path(&identity.config_path) == normalized_path(config), "The running manager uses {}. These settings are for {}. Open Settings for the active config before controlling that instance.",identity.config_path.display(),config.display());
    Ok(())
}

pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(3);

/// One bounded request. The OS pipe owner is checked before control messages.
pub async fn request_at(
    pipe: &str,
    message: &IpcMessage,
    expected_pid: Option<u32>,
    timeout: Duration,
) -> Result<Value> {
    use std::os::windows::io::AsRawHandle;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::ClientOptions;
    use windows::Win32::{Foundation::HANDLE, System::Pipes::GetNamedPipeServerProcessId};
    tokio::time::timeout(timeout, async {
        let mut stream = loop {
            match ClientOptions::new().open(pipe) {
                Ok(stream) => break stream,
                // Another client can occupy a reported pipe instance before
                // it opens. Retry asynchronously inside the same deadline.
                Err(error) if error.raw_os_error() == Some(231) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => return Err(error.into()),
            }
        };
        let mut server_pid = 0;
        unsafe {
            GetNamedPipeServerProcessId(HANDLE(stream.as_raw_handle()), &mut server_pid)?;
        }
        if let Some(expected) = expected_pid {
            ensure!(
                server_pid == expected,
                "The running Wiri process changed. Refresh before trying again."
            );
        }
        let mut bytes = serde_json::to_vec(message)?;
        bytes.push(b'\n');
        stream.write_all(&bytes).await?;
        stream.flush().await?;
        const LIMIT: u64 = 1024 * 1024;
        let mut limited = BufReader::new(stream).take(LIMIT);
        let mut reply = Vec::new();
        limited.read_until(b'\n', &mut reply).await?;
        ensure!(
            !reply.is_empty() && reply.len() < LIMIT as usize,
            "The manager returned an empty or oversized reply."
        );
        let value: Value =
            serde_json::from_slice(&reply).context("The manager returned an invalid reply")?;
        ensure!(
            value.get("success").and_then(Value::as_bool) == Some(true),
            "{}",
            value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("The manager rejected this request. It may be an older build.")
        );
        let result = value.get("result").cloned().unwrap_or(Value::Null);
        if matches!(message, IpcMessage::SettingsStatus) {
            ensure!(
                result["pid"].as_u64() == Some(u64::from(server_pid)),
                "The manager's process identity does not match its IPC pipe."
            );
        }
        Ok(result)
    })
    .await
    .map_err(|_| {
        anyhow!(
            "Wiri did not respond within {} seconds. Your edits have been kept.",
            timeout.as_secs()
        )
    })?
}

pub async fn request(message: &IpcMessage, expected_pid: Option<u32>) -> Result<Value> {
    request_at(
        &crate::ipc::pipe_path(),
        message,
        expected_pid,
        REQUEST_TIMEOUT,
    )
    .await
}

#[derive(Debug, Clone, Default)]
pub struct RuntimeSnapshot {
    pub identity: Option<RuntimeIdentity>,
    pub stopped: bool,
    pub compatible: bool,
    pub message: String,
    pub outputs: String,
    pub workspaces: String,
    pub windows: Value,
}

pub async fn inspect_runtime(config: &Path) -> RuntimeSnapshot {
    let mut snapshot = inspect_status_at(
        &crate::ipc::pipe_path(),
        config,
        &crate::version_string(),
        None,
        REQUEST_TIMEOUT,
    )
    .await;
    if let Some(identity) = snapshot.identity.as_ref().filter(|_| snapshot.compatible) {
        if let Ok(value) = request(&IpcMessage::Outputs, Some(identity.pid)).await {
            snapshot.outputs = serde_json::to_string_pretty(&value).unwrap_or_default();
        }
        if let Ok(value) = request(&IpcMessage::Workspaces, Some(identity.pid)).await {
            snapshot.workspaces = serde_json::to_string_pretty(&value).unwrap_or_default();
        }
        if let Ok(value) = request(&IpcMessage::Windows, Some(identity.pid)).await {
            snapshot.windows = value;
        }
    }
    snapshot
}

async fn inspect_status_at(
    pipe: &str,
    config: &Path,
    version: &str,
    expected_pid: Option<u32>,
    timeout: Duration,
) -> RuntimeSnapshot {
    let identity = match request_at(pipe, &IpcMessage::SettingsStatus, expected_pid, timeout).await
    {
        Ok(value) => match serde_json::from_value::<RuntimeIdentity>(value) {
            Ok(identity) => identity,
            Err(error) => {
                return RuntimeSnapshot {
                    message: format!("Wiri's identity reply could not be read: {error}"),
                    ..Default::default()
                }
            }
        },
        Err(error) => {
            let stopped = error
                .downcast_ref::<std::io::Error>()
                .and_then(|e| e.raw_os_error())
                == Some(2);
            return RuntimeSnapshot {
                stopped,
                message: if stopped {
                    "Wiri is stopped. Settings can be changed before starting it.".into()
                } else {
                    format!("Wiri could not be reached: {error}. If an older build is running, exit it normally before starting this build.")
                },
                ..Default::default()
            };
        }
    };
    let check = verify_identity(&identity, config, version);
    let mut snapshot = RuntimeSnapshot {
        compatible: check.is_ok(),
        message: check.err().map(|e| e.to_string()).unwrap_or_else(|| {
            format!("Running · {} · process {}", identity.version, identity.pid)
        }),
        identity: Some(identity.clone()),
        ..Default::default()
    };
    if snapshot.compatible && identity.config_failed {
        snapshot.message = format!(
            "Running with the previous valid configuration. {}",
            identity.config_error.unwrap_or_default()
        );
    }
    snapshot
}

pub fn companion_path(name: &str) -> Result<PathBuf> {
    Ok(std::env::current_exe()?
        .parent()
        .context("App folder is unavailable")?
        .join(name))
}

pub fn startup_manager(config: &Path) -> Result<crate::hooks::StartupManager> {
    Ok(
        crate::hooks::StartupManager::for_executable(&companion_path("wiri.exe")?)
            .with_config(config),
    )
}

pub fn startup_enabled(config: &Path) -> Result<bool> {
    let manager = startup_manager(config)?;
    if let Some(existing) = manager.get_registered_path_checked()? {
        verify_startup_entry(&existing, &companion_path("wiri.exe")?, config)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

pub fn set_startup(config: &Path, enabled: bool) -> Result<()> {
    let manager = startup_manager(config)?;
    if let Some(existing) = manager.get_registered_path_checked()? {
        let exe = companion_path("wiri.exe")?;
        verify_startup_entry(&existing, &exe, config)?;
    } else if !enabled {
        return Ok(());
    }
    if enabled {
        manager.register()
    } else {
        manager.unregister()
    }
}

fn verify_startup_entry(existing: &str, executable: &Path, config: &Path) -> Result<()> {
    let resolved = crate::config::search::resolve(None);
    let implicit =
        (!resolved.explicit && resolved.path.is_absolute()).then_some(resolved.path.as_path());
    verify_startup_entry_with_default(existing, executable, config, implicit)
}

fn verify_startup_entry_with_default(
    existing: &str,
    executable: &Path,
    config: &Path,
    implicit_default: Option<&Path>,
) -> Result<()> {
    use windows::{
        core::PCWSTR,
        Win32::{
            Foundation::{LocalFree, HLOCAL},
            UI::Shell::CommandLineToArgvW,
        },
    };

    ensure!(
        !existing.contains('\0'),
        "The Wiri startup command contains an embedded NUL; it has been left unchanged."
    );
    let wide: Vec<u16> = existing.encode_utf16().chain(Some(0)).collect();
    let mut count = 0;
    let argv = unsafe { CommandLineToArgvW(PCWSTR(wide.as_ptr()), &mut count) };
    ensure!(
        !argv.is_null(),
        "The Wiri startup command could not be parsed; it has been left unchanged."
    );
    let arguments = unsafe { std::slice::from_raw_parts(argv, count.max(0) as usize) }
        .iter()
        .map(|argument| unsafe { argument.to_string() })
        .collect::<std::result::Result<Vec<_>, _>>();
    unsafe {
        let _ = LocalFree(HLOCAL(argv.cast()));
    }
    let arguments = arguments
        .context("The Wiri startup command is not valid Unicode; it has been left unchanged")?;
    ensure!(!arguments.is_empty() && Path::new(&arguments[0]).is_absolute()
        && normalized_path(Path::new(&arguments[0])) == normalized_path(executable),
        "The existing Wiri startup entry points elsewhere. It has been left unchanged. Repair the installation before changing startup.");
    let selected = match &arguments[1..] {
        [flag, selected] if flag == "--config" => Some(selected.as_str()),
        [argument] => argument.strip_prefix("--config="),
        _ => None,
    };
    let explicit_match = selected.is_some_and(|selected| {
        Path::new(selected).is_absolute()
            && normalized_path(Path::new(selected)) == normalized_path(config)
    });
    // CLI-created daemon-only entries are owned only when the live resolver
    // proves an absolute implicit default with no WIRI_CONFIG/NIRI_CONFIG override.
    let legacy_match = arguments.len() == 1
        && implicit_default.is_some_and(|default| {
            default.is_absolute() && normalized_path(default) == normalized_path(config)
        });
    ensure!(explicit_match || legacy_match,
        "The Wiri startup entry uses a different, implicit, or unsupported configuration command. It has been left unchanged. Expected --config {}.", config.display());
    Ok(())
}

pub async fn start(config: &Path) -> Result<String> {
    use std::os::windows::process::CommandExt;
    validate_start_config(config)?;
    let pipe = crate::ipc::pipe_path();
    let version = crate::version_string();
    let observed = inspect_status_at(&pipe, config, &version, None, REQUEST_TIMEOUT).await;
    ensure!(observed.stopped, "{}", observed.message);
    let daemon = companion_path("wiri.exe")?;
    ensure!(
        daemon.is_file(),
        "Wiri.exe is missing beside Settings. Repair the installation."
    );
    let child = std::process::Command::new(&daemon)
        .arg("--config")
        .arg(config)
        .creation_flags(0x08000000)
        .spawn()?;
    let pid = child.id();
    wait_started_at(&pipe, config, pid, &version, LIFECYCLE_TIMEOUT).await
}

fn validate_start_config(config: &Path) -> Result<()> {
    super::document::SettingsDocument::load(config)
        .map(|_| ())
        .context("Wiri was not started because the selected configuration is invalid or changed while loading")
}

async fn wait_started_at(
    pipe: &str,
    config: &Path,
    pid: u32,
    version: &str,
    timeout: Duration,
) -> Result<String> {
    tokio::time::timeout(timeout, async {
        loop {
            let status = inspect_status_at(pipe, config, version, Some(pid), REQUEST_TIMEOUT).await;
            if let Some(identity) = &status.identity {
                ensure!(identity.pid == pid && status.compatible, "{}", status.message);
                ensure!(!identity.config_failed, "Wiri started but could not load the selected configuration. {}", identity.config_error.as_deref().unwrap_or_default());
                return Ok(status.message);
            }
            ensure!(status.stopped, "{}", status.message);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.map_err(|_| anyhow!("Wiri started as process {pid}, but is not ready yet. Refresh to check it; see Diagnostics if it exited."))?
}

struct ProcessExit(std::os::windows::io::OwnedHandle);

impl ProcessExit {
    fn open(pid: u32) -> Result<Self> {
        use std::os::windows::io::FromRawHandle;
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};

        let handle =
            unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }.with_context(|| {
                format!("Cannot observe process {pid}; stop has not been requested")
            })?;
        // Retain the process object before Quit: neither endpoint disappearance
        // nor later PID reuse can stand in for this particular process exiting.
        Ok(Self(unsafe {
            std::os::windows::io::OwnedHandle::from_raw_handle(handle.0)
        }))
    }

    async fn wait(&self, timeout: Duration) -> Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::WaitForSingleObject,
        };
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match unsafe { WaitForSingleObject(HANDLE(self.0.as_raw_handle()), 0) } {
                WAIT_OBJECT_0 => return Ok(()),
                WAIT_TIMEOUT => {
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    ensure!(
                        !remaining.is_zero(),
                        "Stop was requested, but Wiri has not exited yet. Refresh to check it."
                    );
                    tokio::time::sleep(remaining.min(Duration::from_millis(25))).await;
                }
                _ => {
                    return Err(std::io::Error::last_os_error())
                        .context("Could not observe process exit")
                }
            }
        }
    }
}

pub async fn control(config: &Path, pid: u32, reload: bool) -> Result<String> {
    control_at(
        &crate::ipc::pipe_path(),
        config,
        pid,
        reload,
        &crate::version_string(),
        LIFECYCLE_TIMEOUT,
    )
    .await
}

async fn control_at(
    pipe: &str,
    config: &Path,
    pid: u32,
    reload: bool,
    version: &str,
    timeout: Duration,
) -> Result<String> {
    let value = request_at(
        pipe,
        &IpcMessage::SettingsStatus,
        Some(pid),
        REQUEST_TIMEOUT,
    )
    .await?;
    let identity: RuntimeIdentity = serde_json::from_value(value)?;
    verify_identity(&identity, config, version)?;
    let exiting = if reload {
        None
    } else {
        Some(ProcessExit::open(pid)?)
    };
    request_at(
        pipe,
        if reload {
            &IpcMessage::ReloadConfig
        } else {
            &IpcMessage::Quit
        },
        Some(pid),
        REQUEST_TIMEOUT,
    )
    .await?;
    if let Some(exiting) = exiting {
        exiting.wait(timeout).await?;
        return Ok("Wiri stopped. Your application windows remain open.".into());
    }
    tokio::time::timeout(timeout, async {
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let value = request_at(
                pipe,
                &IpcMessage::SettingsStatus,
                Some(pid),
                REQUEST_TIMEOUT,
            )
            .await?;
            let next: RuntimeIdentity = serde_json::from_value(value)?;
            verify_identity(&next, config, version)?;
            if next.config_revision > identity.config_revision {
                ensure!(
                    !next.config_failed,
                    "Saved on disk, but reload failed: {}",
                    next.config_error.unwrap_or_default()
                );
                return Ok("Saved and reloaded successfully.".into());
            }
        }
    })
    .await
    .map_err(|_| {
        anyhow!("Saved on disk; reload has not been confirmed. Refresh or inspect the log.")
    })?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};

    static NEXT_PIPE: AtomicU64 = AtomicU64::new(0);

    fn fixture_pipe() -> (String, NamedPipeServer) {
        let name = format!(
            r"\\.\pipe\wiri-settings-fixture-{}-{}",
            std::process::id(),
            NEXT_PIPE.fetch_add(1, Ordering::Relaxed)
        );
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&name)
            .unwrap();
        (name, server)
    }

    fn serve_reply(server: NamedPipeServer, reply: Vec<u8>) -> tokio::task::JoinHandle<Vec<u8>> {
        tokio::spawn(async move {
            server.connect().await.unwrap();
            let mut server = BufReader::new(server);
            let mut request = Vec::new();
            server.read_until(b'\n', &mut request).await.unwrap();
            server.get_mut().write_all(&reply).await.unwrap();
            server.get_mut().flush().await.unwrap();
            request
        })
    }

    #[tokio::test]
    async fn named_pipe_status_checks_os_owner_and_sends_exactly_one_json_request() {
        // Omitting framing, trusting a JSON-only PID, or discarding identity fields breaks this boundary.
        let (name, server) = fixture_pipe();
        let reply = serde_json::json!({"success":true,"result":{
            "pid":std::process::id(),"version":"fixture-build",
            "config_path":"C:\\Users\\\u{8a2d}\u{5b9a}\\config file.kdl",
            "executable":"C:\\Programs\\Wiri\\wiri.exe",
            "config_failed":true,"config_error":"fixture invalid draft","config_revision":7
        }});
        let serving = serve_reply(server, format!("{reply}\r\n").into_bytes());

        let value = request_at(
            &name,
            &IpcMessage::SettingsStatus,
            Some(std::process::id()),
            Duration::from_secs(1),
        )
        .await
        .unwrap();

        let identity: RuntimeIdentity = serde_json::from_value(value).unwrap();
        assert_eq!(identity.pid, std::process::id());
        assert_eq!(identity.version, "fixture-build");
        assert_eq!(
            identity.config_path,
            Path::new("C:\\Users\\\u{8a2d}\u{5b9a}\\config file.kdl")
        );
        assert_eq!(identity.executable, Path::new(r"C:\Programs\Wiri\wiri.exe"));
        assert!(identity.config_failed);
        assert_eq!(
            identity.config_error.as_deref(),
            Some("fixture invalid draft")
        );
        assert_eq!(identity.config_revision, 7);
        assert_eq!(serving.await.unwrap(), b"{\"type\":\"settings_status\"}\n");
    }

    #[tokio::test]
    async fn named_pipe_owner_mismatch_does_not_send_a_control_message() {
        // Comparing only the reply PID lets a different process receive Quit before validation.
        let (name, server) = fixture_pipe();
        let serving = tokio::spawn(async move {
            server.connect().await.unwrap();
            let mut received = Vec::new();
            let mut server = server;
            match server.read_to_end(&mut received).await {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
                Err(error) => panic!("unexpected fixture read error: {error}"),
            }
            received
        });

        let error = request_at(
            &name,
            &IpcMessage::Quit,
            Some(std::process::id().wrapping_add(1)),
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("process changed"), "{error:#}");
        assert!(tokio::time::timeout(Duration::from_secs(1), serving)
            .await
            .unwrap()
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn named_pipe_rejects_a_status_pid_that_does_not_own_the_pipe() {
        // A status reply must agree with Windows, even for the initial inspection without an expected PID.
        let (name, server) = fixture_pipe();
        let serving = serve_reply(
            server,
            b"{\"success\":true,\"result\":{\"pid\":0}}\n".to_vec(),
        );
        let error = request_at(
            &name,
            &IpcMessage::SettingsStatus,
            None,
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("does not match its IPC pipe"),
            "{error:#}"
        );
        serving.await.unwrap();
    }

    #[tokio::test]
    async fn named_pipe_rejects_malformed_empty_rejected_and_oversized_replies() {
        // Accepting malformed envelopes or unbounded data can falsely report a successful action.
        for reply in [
            b"not json\n".to_vec(),
            b"\n".to_vec(),
            b"{\"success\":false,\"error\":\"fixture rejected\"}\n".to_vec(),
            b"{\"result\":null}\n".to_vec(),
            vec![b'x'; 1024 * 1024],
        ] {
            let (name, server) = fixture_pipe();
            let serving = serve_reply(server, reply);
            assert!(
                request_at(&name, &IpcMessage::Version, None, Duration::from_secs(1))
                    .await
                    .is_err()
            );
            serving.await.unwrap();
        }
    }

    #[tokio::test]
    async fn named_pipe_timeout_cancels_a_nonresponsive_connection() {
        // A server that accepts but never replies must release the request within its deadline.
        let (name, server) = fixture_pipe();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let serving = tokio::spawn(async move {
            server.connect().await.unwrap();
            let mut server = BufReader::new(server);
            let mut request = Vec::new();
            server.read_until(b'\n', &mut request).await.unwrap();
            let _ = released.await;
            request
        });
        let started = std::time::Instant::now();

        let error = request_at(&name, &IpcMessage::Version, None, Duration::from_millis(60))
            .await
            .unwrap_err();

        assert!(error.to_string().contains("did not respond"), "{error:#}");
        assert!(started.elapsed() < Duration::from_secs(1));
        release.send(()).unwrap();
        assert!(!serving.await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn named_pipe_busy_instance_is_retried_within_the_request_deadline() {
        // A transient ERROR_PIPE_BUSY must not be presented as a stopped or unusable manager.
        let (name, server) = fixture_pipe();
        let held_client = ClientOptions::new().open(&name).unwrap();
        server.connect().await.unwrap();
        let server_name = name.clone();
        let serving = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            // Production replenishes its pool with fresh handles. Keep the first
            // instance alive until the replacement exists, so there is no missing-pipe gap.
            let next = ServerOptions::new()
                .reject_remote_clients(true)
                .create(&server_name)
                .unwrap();
            drop(held_client);
            drop(server);
            next.connect().await.unwrap();
            let mut server = BufReader::new(next);
            let mut request = Vec::new();
            server.read_until(b'\n', &mut request).await.unwrap();
            server
                .get_mut()
                .write_all(b"{\"success\":true,\"result\":\"fixture ready\"}\n")
                .await
                .unwrap();
        });

        let result = request_at(
            &name,
            &IpcMessage::Version,
            None,
            Duration::from_millis(600),
        )
        .await;
        if result.is_err() {
            serving.abort();
            let _ = serving.await;
        } else {
            serving.await.unwrap();
        }
        assert_eq!(result.unwrap(), Value::String("fixture ready".into()));
    }

    #[test]
    fn startup_ownership_checks_the_complete_executable_argument() {
        // A quoted executable prefix followed by non-whitespace names another program.
        let executable = Path::new("C:\\Programs\\Wiri \u{8a2d}\u{5b9a}\\wiri.exe");
        let config = Path::new(r"C:\config file.kdl");
        assert!(verify_startup_entry(
            "\"c:\\programs\\wiri \u{8a2d}\u{5b9a}\\WIRI.EXE\" --config \"C:\\config file.kdl\"",
            executable,
            config
        )
        .is_ok());
        assert!(verify_startup_entry(
            "\"C:\\Programs\\Wiri \u{8a2d}\u{5b9a}\\wiri.exe\"suffix.exe",
            executable,
            config
        )
        .is_err());
        assert!(verify_startup_entry(
            "\"C:\\Programs\\Wiri \u{8a2d}\u{5b9a}\\wiri.exe.old\"",
            executable,
            config
        )
        .is_err());
        assert!(verify_startup_entry("\"C:\\Other\\wiri.exe\"", executable, config).is_err());
    }

    #[test]
    fn startup_ownership_preserves_an_entry_for_another_config_or_ambiguous_arguments() {
        // The same executable can manage another configuration; a global Run value is not owned by every draft.
        let executable = Path::new(r"C:\Apps\Wiri\wiri.exe");
        let config = Path::new(r"C:\Users\owner\selected config.kdl");
        assert!(verify_startup_entry(
            r#""c:\apps\wiri\WIRI.EXE" --config "c:\users\OWNER\selected config.kdl""#,
            executable,
            config
        )
        .is_ok());
        for foreign in [
            r#""C:\Apps\Wiri\wiri.exe" --config "C:\Users\owner\other.kdl""#,
            r#""C:\Apps\Wiri\wiri.exe""#,
            r#""C:\Apps\Wiri\wiri.exe" --config "C:\Users\owner\selected config.kdl" --config "C:\other.kdl""#,
            r#""C:\Apps\Wiri\wiri.exe" --verbose --config "C:\Users\owner\selected config.kdl""#,
        ] {
            assert!(
                verify_startup_entry(foreign, executable, config).is_err(),
                "accepted {foreign}"
            );
        }
    }

    #[test]
    fn legacy_daemon_only_startup_is_owned_only_for_a_proven_implicit_default() {
        // CLI-created legacy startup stays manageable for the known default, while custom/overridden configs stay protected.
        let executable = Path::new(r"C:\Apps\Wiri\wiri.exe");
        let default = Path::new(r"C:\Users\owner\AppData\Roaming\wiri\config.kdl");
        let command = r#""C:\Apps\Wiri\wiri.exe""#;
        assert!(
            verify_startup_entry_with_default(command, executable, default, Some(default)).is_ok()
        );
        assert!(verify_startup_entry_with_default(command, executable, default, None).is_err());
        assert!(verify_startup_entry_with_default(
            command,
            executable,
            Path::new(r"C:\custom.kdl"),
            Some(default)
        )
        .is_err());
        assert!(verify_startup_entry_with_default(
            command,
            executable,
            Path::new("relative.kdl"),
            Some(Path::new("relative.kdl"))
        )
        .is_err());
    }

    #[tokio::test]
    async fn start_readiness_uses_only_the_identity_query() {
        // Fetching Outputs/Windows/Workspaces during readiness needlessly delays a successful start.
        let config = Path::new(r"C:\fixture\config.kdl");
        let (name, server) = fixture_pipe();
        let reply = serde_json::json!({"success":true,"result":{
            "pid":std::process::id(), "version":"fixture-build", "config_path":config,
            "executable":std::env::current_exe().unwrap(), "config_failed":false,
            "config_error":null, "config_revision":1
        }});
        let serving = serve_reply(server, format!("{reply}\n").into_bytes());
        let result = wait_started_at(
            &name,
            config,
            std::process::id(),
            "fixture-build",
            Duration::from_millis(500),
        )
        .await;
        if result.is_err() {
            serving.abort();
            let _ = serving.await;
        } else {
            assert_eq!(serving.await.unwrap(), b"{\"type\":\"settings_status\"}\n");
        }
        assert!(result.unwrap().contains("Running"));
    }

    #[tokio::test]
    async fn stop_requires_os_process_exit_after_the_pipe_disappears() {
        // Losing the endpoint does not mean the known process has stopped; this fixture process stays alive.
        let config = Path::new(r"C:\fixture\config.kdl");
        let (name, server) = fixture_pipe();
        let server_name = name.clone();
        let status = serde_json::json!({"success":true,"result":{
            "pid":std::process::id(), "version":"fixture-build", "config_path":config,
            "executable":std::env::current_exe().unwrap(), "config_failed":false,
            "config_error":null, "config_revision":1
        }});
        let serving = tokio::spawn(async move {
            server.connect().await.unwrap();
            let mut reader = BufReader::new(server);
            let mut messages = Vec::new();
            let mut line = Vec::new();
            reader.read_until(b'\n', &mut line).await.unwrap();
            messages.push(line);
            let next = ServerOptions::new()
                .reject_remote_clients(true)
                .create(&server_name)
                .unwrap();
            reader
                .get_mut()
                .write_all(format!("{status}\n").as_bytes())
                .await
                .unwrap();
            drop(reader);
            next.connect().await.unwrap();
            let mut reader = BufReader::new(next);
            let mut line = Vec::new();
            reader.read_until(b'\n', &mut line).await.unwrap();
            messages.push(line);
            reader
                .get_mut()
                .write_all(b"{\"success\":true,\"result\":null}\n")
                .await
                .unwrap();
            messages
        });

        let result = control_at(
            &name,
            config,
            std::process::id(),
            false,
            "fixture-build",
            Duration::from_millis(120),
        )
        .await;

        assert_eq!(
            serving.await.unwrap(),
            vec![
                b"{\"type\":\"settings_status\"}\n".to_vec(),
                b"{\"type\":\"quit\"}\n".to_vec()
            ]
        );
        assert!(
            result.is_err(),
            "pipe disappearance falsely confirmed process exit: {result:?}"
        );
    }

    #[tokio::test]
    async fn process_exit_observation_tracks_an_owned_hidden_helper() {
        // An OS exit wait must succeed for a real signaled process, without opening or killing Wiri.
        use std::os::windows::process::CommandExt;
        let executable = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32")
            .join("cmd.exe");
        let mut child = std::process::Command::new(executable)
            .args(["/D", "/C", "exit", "/b", "7"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(0x08000000)
            .spawn()
            .unwrap();
        let observed = ProcessExit::open(child.id())
            .unwrap()
            .wait(Duration::from_secs(2))
            .await;
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(7));
        observed.unwrap();
    }

    #[test]
    fn start_preflight_rereads_and_rejects_an_invalid_included_config() {
        // A valid UI load must not authorize fallback startup after a later on-disk include edit.
        let directory = std::env::temp_dir().join(format!(
            "wiri-settings-start-{}-{}",
            std::process::id(),
            NEXT_PIPE.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).unwrap();
        let root = directory.join("config.kdl");
        let part = directory.join("part.kdl");
        std::fs::write(&root, "include \"part.kdl\"\n").unwrap();
        std::fs::write(&part, "layout { gaps 10 }\n").unwrap();
        let _loaded_ui = super::super::document::SettingsDocument::load(&root).unwrap();
        std::fs::write(&part, "layout { gaps -1 }\n").unwrap();

        let result = validate_start_config(&root);

        std::fs::remove_dir_all(&directory).unwrap();
        assert!(
            result.is_err(),
            "invalid effective config could launch Wiri on fallback defaults"
        );
        assert!(format!("{:#}", result.unwrap_err()).contains("part.kdl"));
    }

    #[test]
    fn runtime_control_rejects_another_config_build_or_invalid_identity() {
        let mut id = RuntimeIdentity {
            pid: 123,
            version: "0.2.0 (commit abc123)".into(),
            config_path: PathBuf::from(r"C:\Users\owner\config.kdl"),
            executable: PathBuf::from(r"C:\Apps\Wiri\wiri.exe"),
            config_failed: false,
            config_error: None,
            config_revision: 0,
        };
        assert!(verify_identity(
            &id,
            Path::new(r"c:\users\OWNER\config.kdl"),
            "0.2.0 (commit abc123)"
        )
        .is_ok());
        assert!(verify_identity(&id, Path::new(r"C:\other.kdl"), "0.2.0 (commit abc123)").is_err());
        assert!(verify_identity(&id, &id.config_path, "0.2.0 (commit newer)").is_err());
        id.pid = 0;
        assert!(verify_identity(&id, &id.config_path, &id.version).is_err());
    }
}
