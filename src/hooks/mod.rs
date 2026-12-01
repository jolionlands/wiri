pub mod environment;
pub mod spawner;
pub mod startup;
pub mod switch_events;
pub mod tray;

use anyhow::Result;
use tracing::info;

use crate::backend::BackendHandle;

pub use crate::backend::hooks::clear_backend;
pub use spawner::{Notification, ScreenshotEvent, Spawner};
pub use startup::StartupManager;
pub use tray::{TrayAction, TrayIcon};

/// Manages system-level integrations: tray icon, autostart, config reload.
/// Processes tray actions and dispatches them to the engine.
pub struct SystemIntegration {
    #[allow(dead_code)]
    backend: BackendHandle,
    startup: StartupManager,
    spawner: Spawner,
    tray: TrayIcon,
}

impl SystemIntegration {
    pub async fn new(backend: BackendHandle) -> Self {
        let startup = StartupManager::new();
        let spawner = Spawner::new();
        let mut tray = TrayIcon::new();

        // Initialize the tray icon
        if let Err(e) = tray.setup() {
            tracing::warn!("Failed to setup tray icon: {}", e);
        }

        Self {
            backend,
            startup,
            spawner,
            tray,
        }
    }

    /// Poll for tray actions and return them.
    /// Call this from the main event loop.
    ///
    /// Self-contained tray actions (About, Screenshot) are handled inline here
    /// and never returned to the caller.  Actions that need the engine
    /// (ShowHide, FocusPrevious, CaptureWindow, ReloadConfig, Quit, ...) are
    /// forwarded upward so it can act on them.
    pub fn poll_tray_action(&mut self) -> Option<TrayAction> {
        loop {
            let action = self.tray.try_recv_action()?;
            match action {
                TrayAction::About => {
                    let _ = self.tray.show_balloon(
                        "Wiri",
                        &format!(
                            "Version {}\nA scrollable tiling window manager for Windows.\n\
                             https://github.com/jolionlands/wiri",
                            env!("CARGO_PKG_VERSION"),
                        ),
                    );
                    continue;
                }
                TrayAction::Screenshot => {
                    // Item 3: capture inline so the tray menu is self-contained.
                    // The exact same destination-resolution policy used by the
                    // hotkey path lives here (Pictures → cwd fallback).
                    match self::capture_screenshot_to_pictures() {
                        Ok(path) => {
                            tracing::info!("Tray: screenshot saved to {}", path);
                        }
                        Err(e) => {
                            tracing::warn!("Tray: screenshot failed: {}", e);
                            let _ = self
                                .tray
                                .show_balloon("wiri — screenshot failed", &e.to_string());
                        }
                    }
                    continue;
                }
                other => return Some(other),
            }
        }
    }

    pub async fn run(&mut self) -> Result<()> {
        info!("System integration running");
        Ok(())
    }

    pub fn startup_manager(&self) -> &StartupManager {
        &self.startup
    }

    pub fn spawner(&self) -> &Spawner {
        &self.spawner
    }

    pub fn tray_icon(&self) -> &TrayIcon {
        &self.tray
    }

    pub fn tray_icon_mut(&mut self) -> &mut TrayIcon {
        &mut self.tray
    }
}

/// Shared PNG/clipboard pipeline for the hotkey and tray paths.
/// An empty result means screenshot-path null (clipboard only).
pub fn capture_screenshot_to_pictures() -> anyhow::Result<String> {
    Ok(crate::screenshot::capture(None, None)?.unwrap_or_default())
}

pub fn capture_focused_window_to_pictures(hwnd: isize) -> anyhow::Result<String> {
    Ok(crate::screenshot::capture(Some(hwnd), None)?.unwrap_or_default())
}
