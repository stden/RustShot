//! Shared Win32 monitor capture setup and allocation failure cleanup.

use windows::core::PCWSTR;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleBitmap, CreateDCW, DeleteDC, GetMonitorInfoW, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, HBITMAP, HDC, HMONITOR, MONITORINFOEXW,
};

pub(crate) fn valid_monitor_size(width: i32, height: i32) -> bool {
    width > 0 && height > 0
}

/// Request top-down 32-bit pixels for a validated capture rectangle.
pub(crate) fn top_down_bitmap_info(width: i32, height: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: Default::default(),
    }
}

/// Read the monitor descriptor used for both screenshot and recording capture.
///
/// # Safety
/// The caller must provide a valid monitor handle.
pub(crate) unsafe fn monitor_info(raw_hmonitor: isize) -> Result<MONITORINFOEXW, String> {
    let mut info: MONITORINFOEXW = std::mem::zeroed();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    GetMonitorInfoW(
        HMONITOR(raw_hmonitor as *mut _),
        (&mut info as *mut MONITORINFOEXW).cast(),
    )
    .ok()
    .map_err(|e| format!("GetMonitorInfoW failed: {e}"))?;
    Ok(info)
}

/// Create a monitor DC. On success the caller owns it and must call DeleteDC.
///
/// # Safety
/// The descriptor must come from GetMonitorInfoW and contain a terminated name.
pub(crate) unsafe fn monitor_dc(info: &MONITORINFOEXW) -> Result<HDC, String> {
    let name = PCWSTR(info.szDevice.as_ptr());
    let dc = CreateDCW(name, name, PCWSTR(std::ptr::null()), None);
    if dc.is_invalid() {
        return Err("CreateDCW for monitor failed".to_string());
    }
    Ok(dc)
}

/// Allocate a capture bitmap, releasing both caller-owned DCs on failure.
///
/// # Safety
/// Both DCs must be valid, distinct, owned by the caller and not previously
/// released. On success ownership stays with the caller, including the bitmap;
/// on error the caller must not use or delete either DC again.
pub(crate) unsafe fn capture_bitmap_or_cleanup(
    monitor: HDC,
    memory: HDC,
    width: i32,
    height: i32,
) -> Result<HBITMAP, String> {
    let bitmap = CreateCompatibleBitmap(monitor, width, height);
    if bitmap.is_invalid() {
        let _ = DeleteDC(memory);
        let _ = DeleteDC(monitor);
        return Err("CreateCompatibleBitmap failed".to_string());
    }
    Ok(bitmap)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Gdi::{CreateCompatibleDC, DeleteObject};

    #[test]
    fn capture_header_describes_top_down_bgra() {
        let header = top_down_bitmap_info(17, 9).bmiHeader;
        assert_eq!(header.biSize as usize, std::mem::size_of_val(&header));
        assert_eq!((header.biWidth, header.biHeight), (17, -9));
        assert_eq!((header.biPlanes, header.biBitCount), (1, 32));
        assert_eq!(
            header.biCompression,
            windows::Win32::Graphics::Gdi::BI_RGB.0
        );
    }

    #[test]
    fn monitor_dimensions_must_both_be_positive() {
        assert!(valid_monitor_size(1, 1));
        for (w, h) in [(0, 1), (1, 0), (-1, 1), (1, -1)] {
            assert!(!valid_monitor_size(w, h));
        }
    }

    fn two_memory_dcs() -> (HDC, HDC) {
        // SAFETY: CreateCompatibleDC(None) creates a memory DC compatible with the screen.
        unsafe {
            let monitor = CreateCompatibleDC(None);
            let memory = CreateCompatibleDC(None);
            assert!(!monitor.is_invalid());
            assert!(!memory.is_invalid());
            (monitor, memory)
        }
    }

    #[test]
    fn monitor_info_rejects_null_handle() {
        // SAFETY: 0 is an invalid HMONITOR; GetMonitorInfoW safely returns FALSE.
        let err = unsafe { monitor_info(0) }.unwrap_err();
        assert!(err.contains("GetMonitorInfoW failed"), "{err}");
    }

    #[test]
    fn monitor_dc_rejects_empty_device_name() {
        // SAFETY: Zeroed MONITORINFOEXW has a NUL-terminated empty szDevice.
        let info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
        let err = unsafe { monitor_dc(&info) }.unwrap_err();
        assert_eq!(err, "CreateDCW for monitor failed");
    }

    #[test]
    fn capture_bitmap_or_cleanup_fails_and_releases_dcs_on_invalid_dimensions() {
        let (monitor, memory) = two_memory_dcs();
        // SAFETY: Negative dimensions fail CreateCompatibleBitmap; helper deletes both DCs.
        let err = unsafe { capture_bitmap_or_cleanup(monitor, memory, -1, -1) }.unwrap_err();
        assert_eq!(err, "CreateCompatibleBitmap failed");
    }

    #[test]
    fn capture_bitmap_or_cleanup_creates_bitmap_for_valid_dimensions() {
        let (monitor, memory) = two_memory_dcs();
        // SAFETY: Valid DCs and 1x1 dimensions succeed; all owned GDI handles are deleted below.
        unsafe {
            let bitmap = capture_bitmap_or_cleanup(monitor, memory, 1, 1).unwrap();
            assert!(!bitmap.is_invalid());
            assert!(DeleteObject(bitmap.into()).as_bool());
            assert!(DeleteDC(memory).as_bool());
            assert!(DeleteDC(monitor).as_bool());
        }
    }
}
