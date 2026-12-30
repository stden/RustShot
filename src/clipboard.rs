//! Clipboard image ownership shared by tray capture actions.

pub fn copy_image(
    owner: &mut Option<arboard::Clipboard>,
    image: &image::RgbaImage,
) -> Result<(), String> {
    let clipboard = match owner {
        Some(clipboard) => clipboard,
        None => owner.insert(
            arboard::Clipboard::new().map_err(|e| format!("Failed to access clipboard: {e}"))?,
        ),
    };
    clipboard
        .set_image(arboard::ImageData {
            width: image.width() as usize,
            height: image.height() as usize,
            bytes: std::borrow::Cow::Borrowed(image.as_raw()),
        })
        .map_err(|e| format!("Failed to copy to clipboard: {e}"))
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
