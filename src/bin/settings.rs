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
    #[arg(long, default_value_t = 1120)]
    width: i32,
    #[arg(long, default_value_t = 780)]
    height: i32,
    /// Appearance override for native previews; normally follows Windows.
    #[arg(long, value_enum, default_value = "system")]
    theme: PreviewTheme,
    /// Exercise the real controls using an isolated configuration fixture.
    #[arg(long)]
    self_test: Option<PathBuf>,
    /// Render the on-screen shortcut guide for this config to a BMP, over a plain
    /// backdrop.  --width/--height are the work area in logical pixels, --dpi its scale.
    #[arg(long)]
    render_guide: Option<PathBuf>,
}

/// The guide exactly as the manager would build it for `config`, painted offscreen.
fn render_guide(
    config: &std::path::Path,
    out: &std::path::Path,
    appearance: wiri::settings::theme::Appearance,
    dpi: u32,
    width: i32,
    height: i32,
) -> anyhow::Result<()> {
    let decoded = wiri::config::decode::decode_file(config);
    anyhow::ensure!(!decoded.has_errors(), "The configuration has errors.");
    let config = decoded.config;
    let prefix =
        wiri::input::mod_key_flags(&config.input.mod_key).unwrap_or(wiri::input::DEFAULT_MOD_KEY);
    let guide = wiri::overlay::shortcut_guide::with_pointer_section(
        wiri::overlay::shortcut_guide::build(
            &wiri::backend::message_loop::config_bindings(&config),
            prefix,
        ),
        &config,
    );
    let theme = wiri::settings::theme::Theme::load(appearance);
    let palette = wiri::overlay::guide_paint::Palette::card(&theme);
    let scale = dpi.max(96) as f64 / 96.0;
    let card = wiri::overlay::guide_paint::render_card(
        &guide,
        &palette,
        scale,
        (width as f64 * scale) as i32,
        (height as f64 * scale) as i32,
        0,
    )
    .ok_or_else(|| anyhow::anyhow!("The guide could not be painted."))?;
    let backdrop = if theme.dark { 0x2f3b48 } else { 0x9fb2c4 };
    std::fs::write(out, wiri::overlay::guide_paint::card_bmp(&card, backdrop))?;
    Ok(())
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
    let testing = args.validate
        || args.render.is_some()
        || args.self_test.is_some()
        || args.render_guide.is_some();
    let result = (|| -> anyhow::Result<()> {
        if let Some(out) = args.self_test {
            return wiri::settings::ui::self_test(&out);
        }
        let selected = wiri::config::search::resolve(args.config);
        // Match the daemon's first-run policy. Explicit CLI/environment paths
        // and offline validation/preview never create a configuration.
        if !args.validate && args.render.is_none() && args.render_guide.is_none() {
            selected.create_default()?;
        }
        let path = if selected.path.is_absolute() {
            selected.path
        } else {
            std::env::current_dir()?.join(selected.path)
        };
        let appearance = match args.theme {
            PreviewTheme::System => wiri::settings::theme::Appearance::System,
            PreviewTheme::Light => wiri::settings::theme::Appearance::Light,
            PreviewTheme::Dark => wiri::settings::theme::Appearance::Dark,
        };
        if let Some(out) = &args.render_guide {
            return render_guide(&path, out, appearance, args.dpi, args.width, args.height);
        }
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
            appearance,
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
