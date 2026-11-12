//! On-demand native Windows settings. No console or background manager starts on open.
#![windows_subsystem = "windows"]

use clap::{Parser, ValueEnum};
use std::path::PathBuf;
use windows::core::PCWSTR;
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

#[derive(Clone, Copy, Default, ValueEnum)]
enum PreviewTheme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Parser)]
#[command(name = "wiri-settings", version, about = "Wiri native settings")]
struct Args {
    #[arg(short, long)]
    config: Option<PathBuf>,
    /// Validate configuration without opening a window or starting Wiri.
    #[arg(long)]
    validate: bool,
    /// Render an owned preview of the actual native controls to a BMP.
    #[arg(long)]
    render: Option<PathBuf>,
    #[arg(long, default_value_t = 0)]
    page: usize,
    #[arg(long, default_value_t = 0)]
    dpi: u32,
    #[arg(long, default_value_t = 1000)]
    width: i32,
    #[arg(long, default_value_t = 760)]
    height: i32,
    /// Appearance override for native previews; normally follows Windows.
    #[arg(long, value_enum, default_value = "system")]
    theme: PreviewTheme,
    /// Exercise the real controls using an isolated configuration fixture.
    #[arg(long)]
    self_test: Option<PathBuf>,
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

fn main() {
    let args = match Args::try_parse() {
        Ok(args) => args,
        Err(error) => {
            wiri::logging::attach_parent_console();
            error.exit()
        }
    };
    let testing = args.validate || args.render.is_some() || args.self_test.is_some();
    let result = (|| -> anyhow::Result<()> {
        if let Some(out) = args.self_test {
            return wiri::settings::ui::self_test(&out);
        }
        let selected = wiri::config::search::resolve(args.config);
        // Match the daemon's first-run policy. Explicit CLI/environment paths
        // and offline validation/preview never create a configuration.
        if !args.validate && args.render.is_none() {
            selected.create_default()?;
        }
        let path = if selected.path.is_absolute() {
            selected.path
        } else {
            std::env::current_dir()?.join(selected.path)
        };
        if args.validate {
            let document = wiri::settings::document::SettingsDocument::load(&path)?;
            wiri::logging::attach_parent_console();
            println!("Configuration is valid: {}", document.path.display());
            return Ok(());
        }
        wiri::settings::ui::run(wiri::settings::ui::Options {
            config: path,
            render: args.render,
            page: args.page,
            dpi: args.dpi,
            width: args.width,
            height: args.height,
            appearance: match args.theme {
                PreviewTheme::System => wiri::settings::theme::Appearance::System,
                PreviewTheme::Light => wiri::settings::theme::Appearance::Light,
                PreviewTheme::Dark => wiri::settings::theme::Appearance::Dark,
            },
        })
    })();
    if let Err(error) = result {
        if testing {
            wiri::logging::attach_parent_console();
            eprintln!("{error:#}");
        } else {
            unsafe {
                MessageBoxW(
                    None,
                    PCWSTR(wide(&format!("Wiri Settings could not open.\n\n{error:#}")).as_ptr()),
                    PCWSTR(wide("Wiri Settings").as_ptr()),
                    MB_OK | MB_ICONERROR,
                );
            }
        }
        std::process::exit(1);
    }
}
