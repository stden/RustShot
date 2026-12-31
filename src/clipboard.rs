//! Clipboard image ownership shared by tray capture actions.

pub(crate) fn access_error(error: impl std::fmt::Display) -> String {
    format!("Failed to access clipboard: {error}")
}

#[cfg_attr(coverage_nightly, coverage(off))]
pub fn copy_image(
    owner: &mut Option<arboard::Clipboard>,
    image: &image::RgbaImage,
) -> Result<(), String> {
    copy_image_with(owner, image, arboard::Clipboard::new, |clipboard, data| {
        clipboard.set_image(data)
    })
}

/// Keep the ownership policy independent of the platform clipboard connection.
fn copy_image_with<'image, C, E1, E2>(
    owner: &mut Option<C>,
    image: &'image image::RgbaImage,
    create_clipboard: impl FnOnce() -> Result<C, E1>,
    set_image: impl FnOnce(&mut C, arboard::ImageData<'image>) -> Result<(), E2>,
) -> Result<(), String>
where
    E1: std::fmt::Display,
    E2: std::fmt::Display,
{
    let clipboard = match owner {
        Some(clipboard) => clipboard,
        None => owner.insert(create_clipboard().map_err(access_error)?),
    };
    set_image(
        clipboard,
        arboard::ImageData {
            width: image.width() as usize,
            height: image.height() as usize,
            bytes: std::borrow::Cow::Borrowed(image.as_raw()),
        },
    )
    .map_err(|e| format!("Failed to copy to clipboard: {e}"))
}

#[cfg(all(test, windows))]
pub(crate) use tests::with_busy_clipboard;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    type CopiedFrames = Vec<(usize, usize, Vec<u8>)>;

    fn sample_image(pixel: [u8; 4]) -> RgbaImage {
        let mut img = RgbaImage::new(2, 1);
        img.put_pixel(0, 0, Rgba(pixel));
        img.put_pixel(1, 0, Rgba([pixel[3], pixel[2], pixel[1], pixel[0]]));
        img
    }

    #[cfg(windows)]
    pub(crate) fn with_busy_clipboard(action: impl FnOnce() + Send + 'static) {
        use windows::core::w;
        use windows::Win32::UI::WindowsAndMessaging::*;

        // A null HWND would allow another null-HWND opener to share access.
        // Use a message-only window and never read or empty the clipboard.
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                None,
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .unwrap();
        let lock = clipboard_win::Clipboard::new_attempts_for(window.0, 200).unwrap();
        std::thread::spawn(move || {
            assert!(clipboard_win::Clipboard::new().is_err());
            action();
        })
        .join()
        .unwrap();
        drop(lock);
        unsafe { DestroyWindow(window).unwrap() };
    }

    #[test]
    #[cfg(windows)]
    fn busy_clipboard_rejects_borrowed_and_owned_images_without_losing_owner() {
        with_busy_clipboard(|| {
            let image = sample_image([10, 20, 30, 255]);
            let mut owner = None;
            let expected = format!(
                "Failed to copy to clipboard: {}",
                arboard::Error::ClipboardOccupied
            );
            assert_eq!(copy_image(&mut owner, &image).unwrap_err(), expected);
            assert!(owner.is_some(), "retain the connection for retry");
            let error = crate::deliver_selection(image).unwrap_err();
            assert_eq!(error, expected);
        });
    }

    #[test]
    fn copy_image_initializes_owner_and_copies_rgba_bytes() {
        let mut owner: Option<CopiedFrames> = None;
        let image = sample_image([10, 20, 30, 255]);
        let mut creates = 0usize;

        copy_image_with(
            &mut owner,
            &image,
            || {
                creates += 1;
                Ok::<_, &str>(Vec::new())
            },
            |slot, data| {
                assert!(matches!(data.bytes, std::borrow::Cow::Borrowed(_)));
                slot.push((data.width, data.height, data.bytes.into_owned()));
                Ok::<_, &str>(())
            },
        )
        .unwrap();

        assert_eq!(creates, 1);
        let stored = owner.as_ref().expect("owner should be initialized");
        assert_eq!(stored, &vec![(2, 1, image.as_raw().to_vec())]);
    }

    #[test]
    fn copy_image_reuses_existing_owner_without_recreating() {
        let mut owner = None;
        let mut creates = 0;
        let images = [sample_image([1, 2, 3, 200]), sample_image([30, 20, 10, 0])];

        for image in &images {
            copy_image_with(
                &mut owner,
                image,
                || {
                    creates += 1;
                    Ok::<_, &str>(CopiedFrames::new())
                },
                |slot, data| {
                    slot.push((data.width, data.height, data.bytes.into_owned()));
                    Ok::<_, &str>(())
                },
            )
            .unwrap();
        }

        assert_eq!(creates, 1);
        assert_eq!(owner.unwrap(), images.map(|image| (2, 1, image.into_raw())));
    }

    #[test]
    fn copy_image_reports_clipboard_access_error_without_storing_owner() {
        let mut owner: Option<()> = None;
        let image = sample_image([4, 5, 6, 255]);

        let writes = std::cell::Cell::new(0);
        let write = |_: &mut (), data: arboard::ImageData<'_>| {
            writes.set(writes.get() + 1);
            assert_eq!(data.bytes.as_ref(), image.as_raw());
            Ok::<_, &str>(())
        };
        let err = copy_image_with(&mut owner, &image, || Err("no display"), write).unwrap_err();

        assert_eq!(err, "Failed to access clipboard: no display");
        assert!(owner.is_none());
        assert_eq!(writes.get(), 0);
        copy_image_with(&mut owner, &image, || Ok::<_, &str>(()), write).unwrap();
        assert_eq!(owner, Some(()));
        assert_eq!(writes.get(), 1);
    }

    #[test]
    fn copy_image_reports_set_image_error_while_retaining_owner() {
        let mut owner: Option<&'static str> = None;
        let image = sample_image([7, 8, 9, 255]);

        let mut creates = 0;
        let mut connect = || {
            creates += 1;
            Ok::<_, &str>("clipboard-handle")
        };
        let err = copy_image_with(&mut owner, &image, &mut connect, |_, _| {
            Err::<(), &str>("busy")
        })
        .unwrap_err();

        assert_eq!(err, "Failed to copy to clipboard: busy");
        assert_eq!(owner, Some("clipboard-handle"));
        copy_image_with(&mut owner, &image, connect, |clipboard, data| {
            assert_eq!(*clipboard, "clipboard-handle");
            assert_eq!(data.bytes.as_ref(), image.as_raw().as_slice());
            Ok::<_, &str>(())
        })
        .unwrap();
        assert_eq!(creates, 1);
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn missing_display_reports_access_failure_without_installing_an_owner() {
    if !crate::desktop_test::run_in_session("tty") {
        return;
    }

    let mut owner = None;
    let error = copy_image(&mut owner, &image::RgbaImage::new(1, 1)).unwrap_err();
    assert!(error.starts_with("Failed to access clipboard:"), "{error}");
    assert!(owner.is_none());

    // Standalone selection must report a failed clipboard handoff to the caller.
    let error = crate::deliver_selection(image::RgbaImage::new(1, 1)).unwrap_err();
    assert!(error.starts_with("Failed to access clipboard:"), "{error}");
}
