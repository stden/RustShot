//! Clipboard image ownership shared by tray capture actions.

pub fn copy_image(
    owner: &mut Option<arboard::Clipboard>,
    image: &image::RgbaImage,
) -> Result<(), String> {
    copy_image_with(owner, image, arboard::Clipboard::new, |clipboard, data| {
        clipboard.set_image(data)
    })
}

/// Keep the ownership policy independent of the platform clipboard connection.
fn copy_image_with<'image, T, E: std::fmt::Display>(
    owner: &mut Option<T>,
    image: &'image image::RgbaImage,
    create: impl FnOnce() -> Result<T, E>,
    write: impl FnOnce(&mut T, arboard::ImageData<'image>) -> Result<(), E>,
) -> Result<(), String> {
    let clipboard = match owner {
        Some(clipboard) => clipboard,
        None => owner.insert(create().map_err(|e| format!("Failed to access clipboard: {e}"))?),
    };
    write(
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
mod tests {
    use super::*;

    #[test]
    fn creates_owner_once_and_preserves_rgba_dimensions_and_pixels() {
        let image = image::RgbaImage::from_raw(2, 1, vec![1, 2, 3, 255, 4, 5, 6, 128]).unwrap();
        let mut owner = None;
        let write = |clipboard: &mut Vec<u8>, data: arboard::ImageData<'_>| {
            assert_eq!((data.width, data.height), (2, 1));
            assert!(matches!(data.bytes, std::borrow::Cow::Borrowed(_)));
            clipboard.extend_from_slice(data.bytes.as_ref());
            Ok::<_, &str>(())
        };
        copy_image_with(&mut owner, &image, || Ok(Vec::new()), write).unwrap();
        copy_image_with(&mut owner, &image, || panic!("owner must be reused"), write).unwrap();
        assert_eq!(
            owner.unwrap(),
            [image.as_raw().as_slice(), image.as_raw().as_slice()].concat()
        );
    }

    #[test]
    fn does_not_install_an_owner_when_connection_fails() {
        let image = image::RgbaImage::new(1, 1);
        let mut owner: Option<()> = None;
        let error = copy_image_with(
            &mut owner,
            &image,
            || Err("unavailable"),
            |_, _| panic!("write must not be called without an owner"),
        )
        .unwrap_err();
        assert_eq!(error, "Failed to access clipboard: unavailable");
        assert!(owner.is_none());
    }

    #[test]
    fn preserves_owner_on_write_failure_and_can_retry() {
        let image = image::RgbaImage::new(1, 1);
        let mut owner = None;
        let error = copy_image_with(&mut owner, &image, || Ok(42), |_, _| Err("busy")).unwrap_err();
        assert_eq!(error, "Failed to copy to clipboard: busy");
        assert_eq!(owner, Some(42));
        copy_image_with(
            &mut owner,
            &image,
            || panic!("reuse owner"),
            |value, _| {
                assert_eq!(*value, 42);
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
