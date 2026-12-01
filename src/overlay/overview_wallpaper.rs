//! Decodes a monitor's wallpaper off the overview thread and caches the finished backdrop.
use super::appearance::backdrop_pixel;
use crate::config::overview_config::{OverviewConfig, WallpaperConfig};
use crate::utils::Rect;
use anyhow::{ensure, Result};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, CLSCTX_INPROC_SERVER,
};
use windows::Win32::UI::Shell::{DesktopWallpaper, IDesktopWallpaper};

#[derive(Clone, Copy, PartialEq)]
struct Request {
    bounds: Rect,
    backdrop: [u8; 4],
    style: WallpaperConfig,
}

#[derive(Default)]
pub(super) struct Cache {
    request: Option<Request>,
    pending: Option<Receiver<Option<Vec<u32>>>>,
    pixels: Option<Vec<u32>>,
}

impl Cache {
    pub(super) fn pixels(&self) -> Option<&[u32]> {
        self.pixels.as_deref()
    }

    pub(super) fn update(
        &mut self,
        bounds: Rect,
        config: OverviewConfig,
        wake: impl FnOnce() + Send + 'static,
    ) -> bool {
        let next =
            (config.wallpaper.enabled && config.wallpaper.opacity > 0.0).then_some(Request {
                bounds,
                backdrop: config.backdrop_color,
                style: config.wallpaper,
            });
        if next != self.request {
            self.request = next;
            self.pending = next.and_then(|request| {
                let (tx, rx) = mpsc::channel();
                std::thread::Builder::new()
                    .name("wiri-overview-wallpaper".into())
                    .spawn(move || {
                        let pixels = match load(request) {
                            Ok(pixels) => pixels,
                            Err(error) => {
                                tracing::debug!("Overview wallpaper unavailable: {error}");
                                None
                            }
                        };
                        if tx.send(pixels).is_ok() {
                            wake();
                        }
                    })
                    .ok()?;
                Some(rx)
            });
            return self.pixels.take().is_some();
        }
        match self.pending.as_ref().map(Receiver::try_recv) {
            Some(Ok(pixels)) => {
                self.pending = None;
                self.pixels = pixels;
                self.pixels.is_some()
            }
            Some(Err(TryRecvError::Disconnected)) => {
                self.pending = None;
                false
            }
            _ => false,
        }
    }
}

struct ShellString(PWSTR);

impl ShellString {
    fn as_pcwstr(&self) -> PCWSTR {
        PCWSTR(self.0 .0)
    }
}

impl Drop for ShellString {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0 .0.cast())) };
    }
}

unsafe fn desktop_wallpaper(bounds: Rect) -> Result<ShellString> {
    let desktop: IDesktopWallpaper = CoCreateInstance(&DesktopWallpaper, None, CLSCTX_ALL)?;
    for index in 0..desktop.GetMonitorDevicePathCount()? {
        let Ok(device) = desktop.GetMonitorDevicePathAt(index) else {
            continue;
        };
        let device = ShellString(device);
        if desktop.GetMonitorRECT(device.as_pcwstr()).is_ok_and(|r| {
            (r.left, r.top, r.right, r.bottom)
                == (bounds.loc.x, bounds.loc.y, bounds.right(), bounds.bottom())
        }) {
            return Ok(ShellString(desktop.GetWallpaper(device.as_pcwstr())?));
        }
    }
    Ok(ShellString(desktop.GetWallpaper(PCWSTR::null())?))
}

fn cover_crop(source: (u32, u32), target: (u32, u32)) -> Rect {
    let (width, height) = (u64::from(source.0), u64::from(source.1));
    let (target_w, target_h) = (u64::from(target.0), u64::from(target.1));
    let crop_w = width.min((height * target_w / target_h).max(1));
    let crop_h = height.min((width * target_h / target_w).max(1));
    Rect::new(
        ((width - crop_w) / 2) as i32,
        ((height - crop_h) / 2) as i32,
        crop_w as u32,
        crop_h as u32,
    )
}

fn load(request: Request) -> Result<Option<Vec<u32>>> {
    let _com = crate::screenshot::ComScope::new()?;
    unsafe {
        let path = desktop_wallpaper(request.bounds)?;
        if path.0.is_null() || *path.0 .0 == 0 {
            return Ok(None);
        }
        let decoded = decode(path.as_pcwstr(), request.bounds, request.style.blur)?;
        let backdrop = backdrop_pixel(request.backdrop).to_le_bytes();
        let opacity = (request.style.opacity * 255.0).round() as u32;
        Ok(Some(
            decoded
                .chunks_exact(4)
                .map(|pixel| blend(pixel, backdrop, opacity))
                .collect(),
        ))
    }
}

unsafe fn decode(path: PCWSTR, bounds: Rect, blur: f64) -> Result<Vec<u8>> {
    let (width, height) = (bounds.size.w, bounds.size.h);
    let stride = width.checked_mul(4).unwrap_or(0);
    let len = stride.checked_mul(height).unwrap_or(0);
    ensure!(len > 0, "invalid wallpaper destination dimensions");
    let factory: IWICImagingFactory =
        CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
    let decoder = factory.CreateDecoderFromFilename(
        path,
        None,
        GENERIC_READ,
        WICDecodeMetadataCacheOnDemand,
    )?;
    let frame = decoder.GetFrame(0)?;
    let (mut src_w, mut src_h) = (0, 0);
    frame.GetSize(&mut src_w, &mut src_h)?;
    ensure!(
        (1..=i32::MAX as u32).contains(&src_w) && (1..=i32::MAX as u32).contains(&src_h),
        "invalid wallpaper image dimensions"
    );
    let crop = cover_crop((src_w, src_h), (width, height));
    let clipper = factory.CreateBitmapClipper()?;
    clipper.Initialize(
        &frame,
        &WICRect {
            X: crop.loc.x,
            Y: crop.loc.y,
            Width: crop.size.w as i32,
            Height: crop.size.h as i32,
        },
    )?;
    let converter = factory.CreateFormatConverter()?;
    converter.Initialize(
        &clipper,
        &GUID_WICPixelFormat32bppPBGRA,
        WICBitmapDitherTypeNone,
        None,
        0.0,
        WICBitmapPaletteTypeCustom,
    )?;
    // A filtered reduce and enlarge pass softens distracting detail efficiently.
    let scale = 1.0 + blur / 2.0;
    let softened = factory.CreateBitmapScaler()?;
    softened.Initialize(
        &converter,
        ((f64::from(width) / scale).round() as u32).max(1),
        ((f64::from(height) / scale).round() as u32).max(1),
        WICBitmapInterpolationModeFant,
    )?;
    let mut pixels = vec![0; len as usize];
    if blur == 0.0 {
        softened.CopyPixels(std::ptr::null(), stride, &mut pixels)?;
    } else {
        let output = factory.CreateBitmapScaler()?;
        output.Initialize(&softened, width, height, WICBitmapInterpolationModeCubic)?;
        output.CopyPixels(std::ptr::null(), stride, &mut pixels)?;
    }
    Ok(pixels)
}

fn blend(pixel: &[u8], backdrop: [u8; 4], opacity: u32) -> u32 {
    let inverse_alpha = 255 * 255 - u32::from(pixel[3]) * opacity;
    let channel = |i: usize| {
        ((u32::from(pixel[i]) * opacity * 255 + u32::from(backdrop[i]) * inverse_alpha + 32_512)
            / 65_025)
            .min(255) as u8
    };
    u32::from_le_bytes([channel(0), channel(1), channel(2), 255])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cover_crops_only_the_excess_axis() {
        assert_eq!(
            cover_crop((1920, 1080), (100, 100)),
            Rect::new(420, 0, 1080, 1080)
        );
        assert_eq!(
            cover_crop((100, 300), (160, 80)),
            Rect::new(0, 125, 100, 50)
        );
        assert_eq!(cover_crop((1, 500), (500, 1)), Rect::new(0, 249, 1, 1));
    }

    #[test]
    fn wallpaper_opacity_blends_premultiplied_pixels_over_backdrop() {
        let backdrop = [20, 40, 60, 255];
        assert_eq!(blend(&[0, 0, 0, 0], backdrop, 255), 0xff3c_2814);
        assert_eq!(blend(&[100, 120, 140, 255], backdrop, 255), 0xff8c_7864);
        assert_eq!(blend(&[100, 120, 140, 255], backdrop, 0), 0xff3c_2814);
        assert_eq!(blend(&[50, 60, 70, 128], backdrop, 255), 0xff64_503c);
    }
}
