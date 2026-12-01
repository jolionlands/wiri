use anyhow::Result;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use tracing::warn;
use windows::core::PCWSTR;
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
};

const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

fn startup_command(exe_path: &str) -> String {
    // Run values are command lines. Always quote the executable, even without spaces.
    // A path from current_exe is unquoted and cannot contain a double quote on Windows.
    format!("\"{exe_path}\"")
}

fn decode_startup_value(kind: REG_VALUE_TYPE, data: &[u8]) -> Result<String> {
    anyhow::ensure!(
        kind == REG_SZ || kind == REG_EXPAND_SZ,
        "Wiri startup has an unexpected registry type; it was left unchanged."
    );
    anyhow::ensure!(
        data.len() >= 2 && data.len().is_multiple_of(2),
        "Wiri startup is not a complete UTF-16 string; it was left unchanged."
    );
    let units: Vec<u16> = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| u16::from_le_bytes(*p))
        .collect();
    anyhow::ensure!(
        units.last() == Some(&0) && !units[..units.len() - 1].contains(&0),
        "Wiri startup has an invalid string terminator; it was left unchanged."
    );
    String::from_utf16(&units[..units.len() - 1]).map_err(Into::into)
}

pub struct StartupManager {
    app_name: String,
    exe_path: String,
    config_path: Option<String>,
}

impl StartupManager {
    pub fn new() -> Self {
        let exe_path = std::env::current_exe()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();

        Self {
            app_name: "wiri".to_string(),
            exe_path,
            config_path: None,
        }
    }

    /// Settings runs in a different executable; always register the daemon.
    pub fn for_executable(path: &std::path::Path) -> Self {
        Self {
            app_name: "wiri".into(),
            exe_path: path.to_string_lossy().into_owned(),
            config_path: None,
        }
    }

    pub fn with_config(mut self, path: &std::path::Path) -> Self {
        self.config_path = Some(path.to_string_lossy().into_owned());
        self
    }

    pub fn command_line(&self) -> String {
        let mut command = startup_command(&self.exe_path);
        if let Some(path) = &self.config_path {
            command.push_str(&format!(" --config \"{path}\""));
        }
        command
    }

    pub fn with_name(mut self, name: &str) -> Self {
        self.app_name = name.to_string();
        self
    }

    pub fn is_registered(&self) -> bool {
        self.get_registered_path().is_some()
    }

    pub fn get_registered_path(&self) -> Option<String> {
        match self.get_registered_path_checked() {
            Ok(value) => value,
            Err(error) => {
                warn!(%error, "Unable to read Wiri startup entry");
                None
            }
        }
    }

    /// A read failure or unexpected value type is not an absent entry. Settings
    /// uses this API before a mutation so it cannot overwrite an unread preimage.
    pub fn get_registered_path_checked(&self) -> Result<Option<String>> {
        unsafe {
            let mut hkey: HKEY = HKEY::default();
            let key_path: Vec<u16> = OsStr::new(RUN_KEY_PATH)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();

            let result = RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR::from_raw(key_path.as_ptr()),
                0,
                KEY_READ,
                &mut hkey,
            );

            if result == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            result.ok()?;

            let value_name: Vec<u16> = OsStr::new(&self.app_name)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();

            let result = (|| -> Result<Option<String>> {
                for _ in 0..3 {
                    let mut size = 0u32;
                    let mut kind = REG_VALUE_TYPE::default();
                    let status = RegQueryValueExW(
                        hkey,
                        PCWSTR(value_name.as_ptr()),
                        None,
                        Some(&mut kind),
                        None,
                        Some(&mut size),
                    );
                    if status == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND {
                        return Ok(None);
                    }
                    status.ok()?;
                    anyhow::ensure!(
                        size <= 1024 * 1024,
                        "Wiri startup entry is unexpectedly large; it was left unchanged."
                    );
                    let mut data = vec![0u8; size as usize];
                    let status = RegQueryValueExW(
                        hkey,
                        PCWSTR(value_name.as_ptr()),
                        None,
                        Some(&mut kind),
                        Some(data.as_mut_ptr()),
                        Some(&mut size),
                    );
                    if status == windows::Win32::Foundation::ERROR_MORE_DATA {
                        continue;
                    }
                    status.ok()?;
                    data.truncate(size as usize);
                    return decode_startup_value(kind, &data).map(Some);
                }
                anyhow::bail!("Wiri startup entry changed while being read; it was left unchanged.")
            })();

            if let Err(e) = RegCloseKey(hkey).ok() {
                warn!(
                    "StartupManager::get_registered_path: RegCloseKey failed: {:?}",
                    e
                );
            }

            result
        }
    }

    pub fn register(&self) -> Result<()> {
        unsafe {
            let mut hkey: HKEY = HKEY::default();
            let key_path: Vec<u16> = OsStr::new(RUN_KEY_PATH)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();

            let result = windows::Win32::System::Registry::RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR::from_raw(key_path.as_ptr()),
                0,
                PCWSTR::null(),
                windows::Win32::System::Registry::REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut hkey,
                None,
            );
            if result.is_err() {
                return Err(anyhow::anyhow!(
                    "Failed to create or open Run registry key: {:?}",
                    result
                ));
            }

            let value_name: Vec<u16> = OsStr::new(&self.app_name)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();

            let command = self.command_line();
            let path_bytes: Vec<u8> = OsStr::new(&command)
                .encode_wide()
                .chain(std::iter::once(0))
                .flat_map(|c| c.to_le_bytes())
                .collect();

            let result = RegSetValueExW(
                hkey,
                PCWSTR::from_raw(value_name.as_ptr()),
                0,
                REG_SZ,
                Some(&path_bytes),
            );
            if result.is_err() {
                let _ = RegCloseKey(hkey).ok();
                return Err(anyhow::anyhow!(
                    "Failed to set registry value: {:?}",
                    result
                ));
            }

            let result = RegCloseKey(hkey);
            if result.is_err() {
                return Err(anyhow::anyhow!(
                    "Failed to close registry key: {:?}",
                    result
                ));
            }
        }

        Ok(())
    }

    pub fn unregister(&self) -> Result<()> {
        unsafe {
            let mut hkey: HKEY = HKEY::default();
            let key_path: Vec<u16> = OsStr::new(RUN_KEY_PATH)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();

            let result = RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR::from_raw(key_path.as_ptr()),
                0,
                KEY_WRITE,
                &mut hkey,
            );
            if result.is_err() {
                return Err(anyhow::anyhow!(
                    "Failed to open Run registry key: {:?}",
                    result
                ));
            }

            let value_name: Vec<u16> = OsStr::new(&self.app_name)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();

            let result = RegDeleteValueW(hkey, PCWSTR::from_raw(value_name.as_ptr()));
            if result.is_err() {
                let _ = RegCloseKey(hkey).ok();
                return Err(anyhow::anyhow!(
                    "Failed to delete registry value: {:?}",
                    result
                ));
            }

            let result = RegCloseKey(hkey);
            if result.is_err() {
                return Err(anyhow::anyhow!(
                    "Failed to close registry key: {:?}",
                    result
                ));
            }
        }

        Ok(())
    }
}

impl Default for StartupManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::startup_command;

    #[test]
    fn startup_preimage_decoding_requires_a_complete_string_type() {
        use windows::Win32::System::Registry::{REG_BINARY, REG_SZ};
        let long = format!("\"C:\\{}\\wiri.exe\"", "長い directory ".repeat(60));
        let data: Vec<u8> = long
            .encode_utf16()
            .chain(Some(0))
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(super::decode_startup_value(REG_SZ, &data).unwrap(), long);
        assert!(super::decode_startup_value(REG_BINARY, &data).is_err());
        assert!(super::decode_startup_value(REG_SZ, &[65, 0, 66]).is_err());
        assert!(super::decode_startup_value(REG_SZ, &[65, 0]).is_err());
    }

    #[test]
    fn settings_registers_the_daemon_with_its_selected_config() {
        let manager =
            super::StartupManager::for_executable(std::path::Path::new(r"C:\Apps\Wiri\wiri.exe"))
                .with_config(std::path::Path::new(r"C:\Users\Zoë\config file.kdl"));
        assert_eq!(
            manager.command_line(),
            r#""C:\Apps\Wiri\wiri.exe" --config "C:\Users\Zoë\config file.kdl""#
        );
        assert!(!manager.command_line().contains("wiri-settings"));
    }

    #[test]
    fn quotes_executable_paths_with_spaces() {
        assert_eq!(
            startup_command(r"C:\Program Files\wiri\wiri.exe"),
            r#""C:\Program Files\wiri\wiri.exe""#
        );
    }

    #[test]
    fn quotes_executable_paths_without_spaces() {
        assert_eq!(
            startup_command(r"C:\wiri\wiri.exe"),
            r#""C:\wiri\wiri.exe""#
        );
    }

    #[test]
    fn preserves_unicode_executable_paths() {
        assert_eq!(
            startup_command(r"C:\Users\Zoë\工具 🦀\wiri.exe"),
            r#""C:\Users\Zoë\工具 🦀\wiri.exe""#
        );
    }

    #[test]
    fn preserves_unc_executable_paths() {
        assert_eq!(
            startup_command(r"\\server\shared apps\wiri.exe"),
            r#""\\server\shared apps\wiri.exe""#
        );
    }
}
