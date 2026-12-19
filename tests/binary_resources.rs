//! The icon and version info `build.rs` embeds, read back from the built executables.
//!
//! Each binary carries its own resources (`winresource`'s `compile_for`), so only the
//! executables themselves show what ships: a unit test inside the library sees none of them.
#![cfg(windows)]

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{FreeLibrary, HANDLE, HMODULE};
use windows::Win32::System::LibraryLoader::{
    FindResourceW, LoadLibraryExW, LoadResource, LockResource, SizeofResource,
    LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_AS_IMAGE_RESOURCE,
};
use windows::Win32::UI::WindowsAndMessaging::{RT_GROUP_ICON, RT_VERSION};

/// Every binary: its path, its `FileDescription` and its `OriginalFilename`.
const BINARIES: [(&str, &str, &str); 3] = [
    (env!("CARGO_BIN_EXE_wiri"), "Wiri", "wiri.exe"),
    (
        env!("CARGO_BIN_EXE_wiri-ctl"),
        "Wiri command-line client",
        "wiri-ctl.exe",
    ),
    (
        env!("CARGO_BIN_EXE_wiri-settings"),
        "Wiri Settings",
        "wiri-settings.exe",
    ),
];

/// A built executable mapped for its resources only: nothing in it runs.
struct ResourceImage(HMODULE);

impl ResourceImage {
    fn open(path: &str) -> Self {
        // SAFETY: LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE maps the file for
        // resource lookups only; none of its code is run or made executable.
        let module = unsafe {
            LoadLibraryExW(
                &HSTRING::from(path),
                HANDLE::default(),
                LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE,
            )
        }
        .unwrap_or_else(|e| panic!("{path} does not load as a resource image: {e}"));
        Self(module)
    }

    /// The bytes of resource `id` of type `kind`, or `None` when the image has none.
    fn resource(&self, kind: PCWSTR, id: u16) -> Option<&[u8]> {
        // SAFETY: the image stays mapped while `self` lives, the returned bytes belong to that
        // mapping, and SizeofResource gives their length.
        unsafe {
            let info = FindResourceW(self.0, PCWSTR(id as usize as *const u16), kind);
            if info.is_invalid() {
                return None;
            }
            let data = LoadResource(self.0, info).ok()?;
            let bytes = LockResource(data) as *const u8;
            if bytes.is_null() {
                return None;
            }
            Some(std::slice::from_raw_parts(
                bytes,
                SizeofResource(self.0, info) as usize,
            ))
        }
    }
}

impl Drop for ResourceImage {
    fn drop(&mut self) {
        // SAFETY: `open` loaded this module, and nothing borrows from it any more.
        let _ = unsafe { FreeLibrary(self.0) };
    }
}

/// The value of `key` in the string table of a `VS_VERSIONINFO` block.
fn version_string(info: &[u8], key: &str) -> Option<String> {
    let words: Vec<u16> = info
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let key: Vec<u16> = key.encode_utf16().chain([0]).collect();
    let after_key = words
        .windows(key.len())
        .position(|window| window == key.as_slice())?
        + key.len();
    // The value starts at the next 32-bit boundary after the key: skip that padding.
    let value: Vec<u16> = words[after_key..]
        .iter()
        .copied()
        .skip_while(|&word| word == 0)
        .take_while(|&word| word != 0)
        .collect();
    Some(String::from_utf16_lossy(&value))
}

#[test]
fn every_binary_embeds_the_application_icon() {
    for (path, _, _) in BINARIES {
        let image = ResourceImage::open(path);
        let group = image
            .resource(RT_GROUP_ICON, 1)
            .unwrap_or_else(|| panic!("{path} has no icon resource 1"));
        // GRPICONDIR: reserved (0), type (1 = icon), then the number of images.
        assert!(group.len() >= 6, "{path}: icon group 1 is truncated");
        assert_eq!(
            group[..4],
            [0, 0, 1, 0],
            "{path}: resource 1 is not an icon group"
        );
        assert!(
            u16::from_le_bytes([group[4], group[5]]) > 0,
            "{path}: icon group 1 holds no images"
        );
    }
}

#[test]
fn every_binary_names_itself_in_its_version_info() {
    for (path, description, file_name) in BINARIES {
        let image = ResourceImage::open(path);
        let info = image
            .resource(RT_VERSION, 1)
            .unwrap_or_else(|| panic!("{path} has no version info"));
        let field = |key| version_string(info, key);
        assert_eq!(
            field("FileDescription").as_deref(),
            Some(description),
            "{path}"
        );
        assert_eq!(
            field("OriginalFilename").as_deref(),
            Some(file_name),
            "{path}"
        );
        assert_eq!(field("ProductName").as_deref(), Some("Wiri"), "{path}");
        assert_eq!(
            field("ProductVersion").as_deref(),
            Some(env!("CARGO_PKG_VERSION")),
            "{path}"
        );
    }
}
