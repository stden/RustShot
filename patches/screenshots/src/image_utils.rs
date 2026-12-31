use anyhow::{anyhow, Result};
use image::RgbaImage;

pub fn vec_to_rgba_image(width: u32, height: u32, buf: Vec<u8>) -> Result<RgbaImage> {
    RgbaImage::from_vec(width, height, buf).ok_or_else(|| anyhow!("buffer not big enough"))
}

#[cfg(any(target_os = "windows", target_os = "macos", test))]
pub fn bgra_to_rgba_image(width: u32, height: u32, mut buf: Vec<u8>) -> Result<RgbaImage> {
    for pixel in buf.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    vec_to_rgba_image(width, height, buf)
}

/// Some platforms e.g. MacOS can have extra bytes at the end of each row.
///
/// See
/// https://github.com/nashaofu/screenshots-rs/issues/29
/// https://github.com/nashaofu/screenshots-rs/issues/38
#[cfg(any(target_os = "macos", test))]
pub fn remove_extra_data(
    width: usize,
    height: usize,
    bytes_per_row: usize,
    mut buf: Vec<u8>,
) -> Vec<u8> {
    let packed = width * 4;
    let rows = height.min(buf.len() / bytes_per_row);
    if bytes_per_row > packed {
        // Moving forward keeps unread rows intact even when the ranges overlap.
        for row in 1..rows {
            let start = row * bytes_per_row;
            buf.copy_within(start..start + packed, row * packed);
        }
    }
    buf.truncate(rows * packed);
    buf
}

#[cfg(any(target_os = "linux", test))]
pub fn png_to_rgba_image(
    filename: &String,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Result<RgbaImage> {
    use image::open;

    let mut dynamic_image = open(filename)?;
    dynamic_image = dynamic_image.crop(x as u32, y as u32, width as u32, height as u32);
    Ok(dynamic_image.to_rgba8())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra() {
        let pixels = vec![1, 2, 3, 4, 255, 254, 253, 252];
        let allocation = pixels.as_ptr();
        let image = bgra_to_rgba_image(2, 1, pixels).unwrap();
        assert_eq!(image.as_raw().as_ptr(), allocation);
        assert_eq!(
            image,
            RgbaImage::from_vec(2, 1, vec![3, 2, 1, 4, 253, 254, 255, 252]).unwrap()
        );
    }

    #[test]
    fn row_compaction_reuses_the_capture_buffer() {
        for stride in [4, 5, 12] {
            let mut pixels = vec![0; stride * 3];
            for (i, row) in pixels.chunks_exact_mut(stride).enumerate() {
                row[..4].fill(i as u8 + 1);
            }
            let allocation = pixels.as_ptr();
            let packed = remove_extra_data(1, 3, stride, pixels);
            assert_eq!(packed, [1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3]);
            assert_eq!(packed.as_ptr(), allocation);
        }
    }

    #[test]
    fn extra_data() {
        let clean = remove_extra_data(
            2,
            2,
            9,
            vec![
                1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 12, 13, 14, 15, 16, 17, 18, 19,
            ],
        );
        assert_eq!(
            clean,
            vec![1, 2, 3, 4, 5, 6, 7, 8, 11, 12, 13, 14, 15, 16, 17, 18]
        );
    }
}
