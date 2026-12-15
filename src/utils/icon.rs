//! wiri's application icon, which the build script embeds as icon resource 1 in every binary.

use tracing::warn;
use windows::core::PCWSTR;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    LoadIconW, LoadImageW, HICON, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR,
};

const APP_ICON_ID: u16 = 1;

/// Loads the embedded icon, using the image in the icon group closest to `size` pixels square.
pub fn embedded_icon(size: i32) -> windows::core::Result<HICON> {
    // SAFETY: LoadImageW accepts an integer resource id in place of a name (MAKEINTRESOURCEW).
    unsafe {
        let module = GetModuleHandleW(None)?;
        let handle = LoadImageW(
            module,
            PCWSTR(APP_ICON_ID as usize as *const u16),
            IMAGE_ICON,
            size,
            size,
            LR_DEFAULTCOLOR,
        )?;
        Ok(HICON(handle.0))
    }
}

/// The embedded icon at `size` pixels. Falls back to the stock application icon, with a warning,
/// when the embedded one cannot be loaded.
pub fn app_icon(size: i32) -> HICON {
    embedded_icon(size).unwrap_or_else(|e| {
        warn!("Embedded application icon failed to load at {size}px, using the stock icon: {e}");
        // SAFETY: IDI_APPLICATION is a predefined system icon id.
        unsafe { LoadIconW(None, IDI_APPLICATION) }.unwrap_or_default()
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_build_embeds_the_application_icon() {
        let icon = super::embedded_icon(16);
        assert!(icon.is_ok(), "icon resource 1 is missing: {icon:?}");
    }
}
