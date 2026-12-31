//! Shared Win32 monitor capture setup and allocation failure cleanup.

use windows::core::PCWSTR;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleBitmap, CreateCompatibleDC, CreateDCW, DeleteDC, DeleteObject, GetMonitorInfoW,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, HBITMAP, HDC, HGDIOBJ, HMONITOR,
    MONITORINFOEXW,
};

/// Get the current cursor position in virtual desktop coordinates.
#[cfg_attr(coverage_nightly, coverage(off))]
pub fn get_cursor_position() -> Result<(i32, i32), String> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

    let mut point = POINT::default();
    // SAFETY: GetCursorPos writes into the caller's live POINT.
    unsafe {
        GetCursorPos(&mut point).map_err(|error| format!("GetCursorPos failed: {error}"))?;
    }
    Ok((point.x, point.y))
}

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
unsafe fn capture_bitmap_or_cleanup(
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

/// Prepare the memory DC for BitBlt. On success the caller must restore
/// the old object, delete the bitmap and delete both device contexts.
///
/// # Safety
/// Transfer a valid owned monitor DC. Errors release all acquired resources.
pub(crate) unsafe fn prepare_capture(
    monitor: HDC,
    width: i32,
    height: i32,
) -> Result<(HDC, HBITMAP, HGDIOBJ), String> {
    let memory = CreateCompatibleDC(Some(monitor));
    prepare_capture_with(monitor, memory, width, height, |dc, bitmap| {
        SelectObject(dc, bitmap)
    })
}

/// # Safety
/// As for prepare_capture. Transfer the result of CreateCompatibleDC and
/// supply SelectObject or a failure that leaves the bitmap unselected.
unsafe fn prepare_capture_with(
    monitor: HDC,
    memory: HDC,
    width: i32,
    height: i32,
    select: impl FnOnce(HDC, HGDIOBJ) -> HGDIOBJ,
) -> Result<(HDC, HBITMAP, HGDIOBJ), String> {
    if memory.is_invalid() {
        let _ = DeleteDC(monitor);
        return Err("CreateCompatibleDC failed".to_string());
    }
    let bitmap = capture_bitmap_or_cleanup(monitor, memory, width, height)?;
    let old = select(memory, bitmap.into());
    if old.is_invalid() {
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(memory);
        let _ = DeleteDC(monitor);
        return Err("SelectObject failed".to_string());
    }
    Ok((memory, bitmap, old))
}

/// # Safety
/// Supply a live memory DC and the object displaced by SelectObject or
/// the null sentinel to exercise the API's failure path.
pub(crate) unsafe fn restore_bitmap(memory: HDC, previous: HGDIOBJ) -> Result<(), String> {
    if SelectObject(memory, previous).is_invalid() {
        return Err("Failed to restore the previous GDI object".to_string());
    }
    Ok(())
}

pub(crate) fn check_scanlines(read: i32, requested: i32) -> Result<(), String> {
    if read != requested {
        return Err("GetDIBits failed".to_string());
    }
    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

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
    fn monitor_capture_stops_if_memory_dc_or_bitmap_selection_fails() {
        let (monitor, memory) = two_memory_dcs();
        // SAFETY: Each failure transfers ownership of the supplied DCs to
        // the helper. Neither test selects the bitmap into another DC.
        unsafe {
            let attempted = std::cell::Cell::new(0);
            let select = |dc: HDC, bitmap: HGDIOBJ| {
                attempted.set(attempted.get() + 1);
                if attempted.get() == 1 {
                    HGDIOBJ::default()
                } else {
                    SelectObject(dc, bitmap)
                }
            };
            let missing = prepare_capture_with(monitor, HDC::default(), 1, 1, select);
            assert_eq!(missing.unwrap_err(), "CreateCompatibleDC failed");
            let (source, target) = two_memory_dcs();
            let invalid = prepare_capture_with(source, target, -1, -1, select);
            assert_eq!(invalid.unwrap_err(), "CreateCompatibleBitmap failed");
            assert_eq!(attempted.get(), 0);
            let other = CreateCompatibleDC(None);
            assert!(!other.is_invalid());
            let rejected = prepare_capture_with(other, memory, 1, 1, select);
            assert_eq!(rejected.unwrap_err(), "SelectObject failed");
            assert_eq!(attempted.get(), 1);

            // A retry with fresh DCs must leave the bitmap selected and owned
            // by the caller, which can restore the old object and clean up.
            let (source, target) = two_memory_dcs();
            let (dc, bitmap, old) = prepare_capture_with(source, target, 1, 1, select).unwrap();
            assert_eq!(dc, target);
            assert_eq!(attempted.get(), 2);
            assert_eq!(SelectObject(dc, old), bitmap.into());
            assert!(DeleteObject(bitmap.into()).as_bool());
            assert!(DeleteDC(dc).as_bool());
            assert!(DeleteDC(source).as_bool());
        }
    }

    #[test]
    fn restoring_a_bitmap_must_succeed_before_reading_its_pixels() {
        let (monitor, memory) = two_memory_dcs();
        // SAFETY: An invalid object cannot replace the original selected
        // object. These two DCs are owned by this test.
        unsafe {
            assert!(restore_bitmap(memory, HGDIOBJ::default()).is_err());
            assert!(DeleteDC(memory).as_bool());
            assert!(DeleteDC(monitor).as_bool());
        }
    }

    #[test]
    fn reject_partial_dib_reads_before_using_uninitialized_pixels() {
        for read in [-1, 0, 7, 9] {
            assert_eq!(check_scanlines(read, 8).unwrap_err(), "GetDIBits failed");
        }
        assert_eq!(check_scanlines(8, 8), Ok(()));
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
