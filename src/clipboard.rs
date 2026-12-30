//! Clipboard image ownership shared by tray capture actions.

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
        None => owner
            .insert(create_clipboard().map_err(|e| format!("Failed to access clipboard: {e}"))?),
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
        let mut owner = Some(CopiedFrames::new());
        let image = sample_image([1, 2, 3, 200]);

        copy_image_with(
            &mut owner,
            &image,
            || -> Result<CopiedFrames, &str> {
                panic!("create_clipboard must not run when owner is already initialized");
            },
            |slot, data| {
                slot.push((data.width, data.height, data.bytes.into_owned()));
                Ok::<_, &str>(())
            },
        )
        .unwrap();

        assert_eq!(owner.unwrap(), vec![(2, 1, image.as_raw().to_vec())]);
    }

    #[test]
    fn copy_image_reports_clipboard_access_error_without_storing_owner() {
        let mut owner: Option<()> = None;
        let image = sample_image([4, 5, 6, 255]);

        let err = copy_image_with(
            &mut owner,
            &image,
            || Err::<(), &str>("no display"),
            |_, _| -> Result<(), &str> { panic!("write must not run without an owner") },
        )
        .unwrap_err();

        assert_eq!(err, "Failed to access clipboard: no display");
        assert!(owner.is_none());
    }

    #[test]
    fn copy_image_reports_set_image_error_while_retaining_owner() {
        let mut owner: Option<&'static str> = None;
        let image = sample_image([7, 8, 9, 255]);

        let err = copy_image_with(
            &mut owner,
            &image,
            || Ok::<_, &str>("clipboard-handle"),
            |_, _| Err::<(), &str>("busy"),
        )
        .unwrap_err();

        assert_eq!(err, "Failed to copy to clipboard: busy");
        assert_eq!(owner, Some("clipboard-handle"));
        copy_image_with(
            &mut owner,
            &image,
            || -> Result<_, &str> { panic!("retry must reuse the existing clipboard") },
            |clipboard, data| {
                assert_eq!(*clipboard, "clipboard-handle");
                assert_eq!(data.bytes.as_ref(), image.as_raw().as_slice());
                Ok::<_, &str>(())
            },
        )
        .unwrap();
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
}
