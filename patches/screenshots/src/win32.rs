use crate::image_utils::bgra_to_rgba_image;
use anyhow::{anyhow, Result};
use display_info::DisplayInfo;
use image::RgbaImage;
use std::{mem, ops::Deref, ptr};
use windows::{
    core::PCWSTR,
    Win32::Graphics::Gdi::{
        CreateCompatibleBitmap, CreateCompatibleDC, CreateDCW, DeleteDC, DeleteObject, GetDIBits,
        GetMonitorInfoW, SelectObject, SetStretchBltMode, StretchBlt, BITMAPINFO, BITMAPINFOHEADER,
        DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITORINFOEXW, SRCCOPY, STRETCH_HALFTONE,
    },
};

// 自动释放资源
macro_rules! drop_box {
    ($type:tt, $value:expr, $drop:expr) => {{
        struct DropBox($type);

        impl Deref for DropBox {
            type Target = $type;

            fn deref(&self) -> &Self::Target {
                &self.0
            }
        }

        impl Drop for DropBox {
            fn drop(&mut self) {
                let _ = $drop(self.0);
            }
        }

        DropBox($value)
    }};
}

fn get_monitor_info_exw(h_monitor: HMONITOR) -> Result<MONITORINFOEXW> {
    let mut monitor_info_exw: MONITORINFOEXW = unsafe { mem::zeroed() };
    monitor_info_exw.monitorInfo.cbSize = mem::size_of::<MONITORINFOEXW>() as u32;
    let monitor_info_exw_ptr = <*mut _>::cast(&mut monitor_info_exw);

    unsafe {
        GetMonitorInfoW(h_monitor, monitor_info_exw_ptr).ok()?;
    };
    Ok(monitor_info_exw)
}

fn capture(display: &DisplayInfo, x: i32, y: i32, width: i32, height: i32) -> Result<RgbaImage> {
    // display-info 0.5 exposes the native handle. Its ID is no longer a device-name hash.
    let monitor_info_exw = get_monitor_info_exw(HMONITOR(display.raw_handle.0))?;

    let sz_device = monitor_info_exw.szDevice;
    let sz_device_ptr = sz_device.as_ptr();

    let dcw_drop_box = drop_box!(
        HDC,
        unsafe {
            CreateDCW(
                PCWSTR(sz_device_ptr),
                PCWSTR(sz_device_ptr),
                PCWSTR(ptr::null()),
                None,
            )
        },
        |dcw| unsafe { DeleteDC(dcw) }
    );

    let compatible_dc_drop_box = drop_box!(
        HDC,
        unsafe { CreateCompatibleDC(Some(*dcw_drop_box)) },
        |compatible_dc| unsafe { DeleteDC(compatible_dc) }
    );

    let h_bitmap_drop_box = drop_box!(
        HBITMAP,
        unsafe { CreateCompatibleBitmap(*dcw_drop_box, width, height) },
        |h_bitmap| unsafe { DeleteObject(HGDIOBJ::from(h_bitmap)) }
    );

    unsafe {
        let previous = SelectObject(*compatible_dc_drop_box, HGDIOBJ::from(*h_bitmap_drop_box));
        if previous.is_invalid() {
            return Err(anyhow!("SelectObject failed"));
        }
        SetStretchBltMode(*dcw_drop_box, STRETCH_HALFTONE);
        let copied = StretchBlt(
            *compatible_dc_drop_box,
            0,
            0,
            width,
            height,
            Some(*dcw_drop_box),
            x,
            y,
            width,
            height,
            SRCCOPY,
        );
        // GetDIBits requires a deselected bitmap, as does DeleteObject on error.
        if SelectObject(*compatible_dc_drop_box, previous).is_invalid() {
            return Err(anyhow!("Failed to deselect capture bitmap"));
        }
        copied.ok()?;
    };

    read_bitmap(width, height, |info, pixels| unsafe {
        GetDIBits(
            *compatible_dc_drop_box,
            *h_bitmap_drop_box,
            0,
            height as u32,
            Some(pixels.as_mut_ptr().cast()),
            info,
            DIB_RGB_COLORS,
        )
    })
}

fn read_bitmap(
    width: i32,
    height: i32,
    read: impl FnOnce(&mut BITMAPINFO, &mut [u8]) -> i32,
) -> Result<RgbaImage> {
    if width <= 0 || height <= 0 {
        return Err(anyhow!("Invalid bitmap dimensions"));
    }
    let len = (width as isize)
        .checked_mul(height as isize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| anyhow!("Bitmap too large"))?;
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            // Ask GDI for top-down rows in the image's final order.
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut pixels = vec![0; len as usize];
    if read(&mut info, &mut pixels) != height {
        return Err(anyhow!("Get RGBA data failed"));
    }
    bgra_to_rgba_image(width as u32, height as u32, pixels)
}

pub fn capture_screen(display_info: &DisplayInfo) -> Result<RgbaImage> {
    let width = ((display_info.width as f32) * display_info.scale_factor) as i32;
    let height = ((display_info.height as f32) * display_info.scale_factor) as i32;

    capture(display_info, 0, 0, width, height)
}

pub fn capture_screen_area(
    display_info: &DisplayInfo,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> Result<RgbaImage> {
    let area_x = ((x as f32) * display_info.scale_factor) as i32;
    let area_y = ((y as f32) * display_info.scale_factor) as i32;
    let area_width = ((width as f32) * display_info.scale_factor) as i32;
    let area_height = ((height as f32) * display_info.scale_factor) as i32;

    capture(display_info, area_x, area_y, area_width, area_height)
}

pub fn capture_screen_area_ignore_sf(
    display_info: &DisplayInfo,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> Result<RgbaImage> {
    capture(display_info, x, y, width as i32, height as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_top_down_bgra_directly_into_image_storage() {
        let mut allocation = ptr::null();
        let image = read_bitmap(1, 2, |info, pixels| {
            assert_eq!(info.bmiHeader.biHeight, -2);
            assert_eq!(info.bmiHeader.biBitCount, 32);
            allocation = pixels.as_ptr();
            pixels.copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
            2
        })
        .unwrap();
        assert_eq!(image.as_raw().as_ptr(), allocation);
        assert_eq!(image.get_pixel(0, 0).0, [3, 2, 1, 4]);
        assert_eq!(image.get_pixel(0, 1).0, [7, 6, 5, 8]);
    }

    #[test]
    fn rejects_incomplete_bitmap_reads() {
        for rows in [0, 1] {
            assert!(read_bitmap(1, 2, |_, _| rows).is_err());
        }
    }
}
