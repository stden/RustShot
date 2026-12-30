use crate::image_utils::vec_to_rgba_image;
use anyhow::{anyhow, Result};
use display_info::DisplayInfo;
use image::RgbaImage;
use xcb::x::{Drawable, Format, GetImage, ImageFormat, ImageOrder};

fn get_pixel8_rgba(bytes: &[u8], bit_order: ImageOrder) -> [u8; 4] {
    let pixel = if bit_order == ImageOrder::LsbFirst {
        bytes[0]
    } else {
        bytes[0] & 7 << 4 | bytes[0] >> 4
    };

    let r = (pixel >> 6) as f32 / 3.0 * 255.0;
    let g = ((pixel >> 2) & 7) as f32 / 7.0 * 255.0;
    let b = (pixel & 3) as f32 / 3.0 * 255.0;

    [r as u8, g as u8, b as u8, 255]
}

fn get_pixel16_rgba(bytes: &[u8], bit_order: ImageOrder) -> [u8; 4] {
    let pixel = if bit_order == ImageOrder::LsbFirst {
        u16::from_le_bytes([bytes[0], bytes[1]])
    } else {
        u16::from_be_bytes([bytes[0], bytes[1]])
    };

    let r = (pixel >> 11) as f32 / 31.0 * 255.0;
    let g = ((pixel >> 5) & 63) as f32 / 63.0 * 255.0;
    let b = (pixel & 31) as f32 / 31.0 * 255.0;

    [r as u8, g as u8, b as u8, 255]
}

fn get_pixel24_32_rgba(bytes: &[u8], bit_order: ImageOrder) -> [u8; 4] {
    if bit_order == ImageOrder::LsbFirst {
        [bytes[2], bytes[1], bytes[0], 255]
    } else {
        [bytes[0], bytes[1], bytes[2], 255]
    }
}

fn capture(x: i32, y: i32, width: u32, height: u32) -> Result<RgbaImage> {
    let (conn, index) = xcb::Connection::connect(None)?;

    let setup = conn.get_setup();
    let screen = setup
        .roots()
        .nth(index as usize)
        .ok_or_else(|| anyhow!("Not found screen"))?;

    let width = u16::try_from(width)?;
    let height = u16::try_from(height)?;
    let get_image_cookie = conn.send_request(&GetImage {
        format: ImageFormat::ZPixmap,
        drawable: Drawable::Window(screen.root()),
        x: x as i16,
        y: y as i16,
        width,
        height,
        plane_mask: u32::MAX,
    });

    let get_image_reply = conn.wait_for_reply(get_image_cookie)?;
    let bytes = get_image_reply.data();
    let depth = get_image_reply.depth();

    let pixmap_format = setup
        .pixmap_formats()
        .iter()
        .find(|item| item.depth() == depth)
        .ok_or(anyhow!("Not found pixmap format"))?;

    decode_zpixmap(
        bytes,
        width,
        height,
        pixmap_format,
        setup.bitmap_format_bit_order(),
    )
}

fn decode_zpixmap(
    bytes: &[u8],
    width: u16,
    height: u16,
    format: &Format,
    bit_order: ImageOrder,
) -> Result<RgbaImage> {
    let get_pixel_rgba = match (format.depth(), format.bits_per_pixel()) {
        (8, 8) => get_pixel8_rgba,
        (16, 16) => get_pixel16_rgba,
        (24, 24 | 32) | (32, 32) => get_pixel24_32_rgba,
        _ => return Err(anyhow!("Unsupported pixmap format: {format:?}")),
    };

    // ZPixmap pads each scanline independently of the stored pixel size.
    let pixel_bytes = usize::from(format.bits_per_pixel() / 8);
    let pad = usize::from(format.scanline_pad() / 8);
    let row_bytes = usize::from(width) * pixel_bytes;
    if pad == 0 || row_bytes == 0 {
        return Err(anyhow!("Invalid pixmap scanline"));
    }
    let stride = row_bytes.div_ceil(pad) * pad;
    if bytes.len() / stride < usize::from(height) {
        return Err(anyhow!("Truncated pixmap"));
    }
    let pixels = usize::from(width) * usize::from(height);
    let mut rgba = Vec::with_capacity(
        pixels
            .checked_mul(4)
            .ok_or_else(|| anyhow!("Pixmap too large"))?,
    );
    for row in bytes.chunks_exact(stride).take(usize::from(height)) {
        for pixel in row[..row_bytes].chunks_exact(pixel_bytes) {
            rgba.extend_from_slice(&get_pixel_rgba(pixel, bit_order));
        }
    }

    vec_to_rgba_image(width.into(), height.into(), rgba)
}

pub fn xorg_capture_screen(display_info: &DisplayInfo) -> Result<RgbaImage> {
    let x = ((display_info.x as f32) * display_info.scale_factor) as i32;
    let y = ((display_info.y as f32) * display_info.scale_factor) as i32;
    let width = ((display_info.width as f32) * display_info.scale_factor) as u32;
    let height = ((display_info.height as f32) * display_info.scale_factor) as u32;

    capture(x, y, width, height)
}

pub fn xorg_capture_screen_area(
    display_info: &DisplayInfo,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> Result<RgbaImage> {
    let area_x = (((x + display_info.x) as f32) * display_info.scale_factor) as i32;
    let area_y = (((y + display_info.y) as f32) * display_info.scale_factor) as i32;
    let area_width = ((width as f32) * display_info.scale_factor) as u32;
    let area_height = ((height as f32) * display_info.scale_factor) as u32;

    capture(area_x, area_y, area_width, area_height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zpixmap_skips_rgb565_row_padding() {
        let bytes = [
            0, 0, 0, 0, 0, 0, 0, 0, // three black pixels and two padding bytes
            0, 248, 224, 7, 31, 0, 0, 0, // red, green, blue and padding
        ];
        let format = Format::new(16, 16, 32);
        let image = decode_zpixmap(&bytes, 3, 2, &format, ImageOrder::LsbFirst).unwrap();
        assert_eq!(image.get_pixel(0, 1).0, [255, 0, 0, 255]);
        assert_eq!(image.get_pixel(2, 1).0, [0, 0, 255, 255]);
        assert!(decode_zpixmap(&bytes[..12], 3, 2, &format, ImageOrder::LsbFirst).is_err());
    }
}
