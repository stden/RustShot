//! Runtime-dispatched SIMD pixel conversion kernels with scalar fallbacks.
//!
//! Default portable builds target baseline x86-64 (SSE2 only), so these helpers
//! probe `AVX2` and `SSSE3` at runtime and fall back to scalar chunk loops for
//! trailing pixels or unsupported targets.

use std::mem::MaybeUninit;

#[cfg(target_arch = "x86")]
use std::arch::x86::*;
#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
const SWIZZLE_SWAP_RB: [u8; 16] = [2, 1, 0, 3, 6, 5, 4, 7, 10, 9, 8, 11, 14, 13, 12, 15];

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
const SWIZZLE_SWAP_RB_ZERO_ALPHA: [u8; 16] = [
    2, 1, 0, 0x80, 6, 5, 4, 0x80, 10, 9, 8, 0x80, 14, 13, 12, 0x80,
];

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
const ALPHA_ZERO: [u8; 4] = [0, 0, 0, 0];

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
const ALPHA_OPAQUE: [u8; 4] = [0, 0, 0, 255];

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn shuffle_rgba_bytes_avx2(
    dst: *mut u8,
    src: Option<*const u8>,
    byte_len: usize,
    mask: [u8; 16],
    alpha_or: [u8; 4],
) -> usize {
    let shuf128 = _mm_loadu_si128(mask.as_ptr().cast());
    let shuf256 = _mm256_broadcastsi128_si256(shuf128);
    let or_mask = _mm256_set1_epi32(i32::from_le_bytes(alpha_or));
    let src_ptr = src.unwrap_or(dst.cast_const());
    let mut offset = 0usize;

    while offset + 32 <= byte_len {
        let v = _mm256_loadu_si256(src_ptr.add(offset).cast());
        let shuffled = _mm256_shuffle_epi8(v, shuf256);
        let out = _mm256_or_si256(shuffled, or_mask);
        _mm256_storeu_si256(dst.add(offset).cast(), out);
        offset += 32;
    }

    offset
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "ssse3")]
unsafe fn shuffle_rgba_bytes_ssse3(
    dst: *mut u8,
    src: Option<*const u8>,
    byte_len: usize,
    mask: [u8; 16],
    alpha_or: [u8; 4],
) -> usize {
    let shuf = _mm_loadu_si128(mask.as_ptr().cast());
    let or_mask = _mm_set1_epi32(i32::from_le_bytes(alpha_or));
    let src_ptr = src.unwrap_or(dst.cast_const());
    let mut offset = 0usize;

    while offset + 16 <= byte_len {
        let v = _mm_loadu_si128(src_ptr.add(offset).cast());
        let shuffled = _mm_shuffle_epi8(v, shuf);
        let out = _mm_or_si128(shuffled, or_mask);
        _mm_storeu_si128(dst.add(offset).cast(), out);
        offset += 16;
    }

    offset
}

/// Number of complete pixels to process with each instruction set, in order.
/// The remaining pixels use the scalar path.
#[cfg(any(test, target_arch = "x86", target_arch = "x86_64"))]
#[inline]
fn vector_prefixes(pixels: usize, avx2: bool, ssse3: bool) -> (usize, usize) {
    let wide = if avx2 { pixels / 8 * 8 } else { 0 };
    let narrow = if ssse3 { (pixels - wide) / 4 * 4 } else { 0 };
    (wide, narrow)
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[inline]
fn native_prefixes(pixels: usize) -> (usize, usize) {
    vector_prefixes(
        pixels,
        std::arch::is_x86_feature_detected!("avx2"),
        std::arch::is_x86_feature_detected!("ssse3"),
    )
}

/// Return the number of complete pixels transformed by the vector kernels.
/// The caller supplies four bytes per pixel, either in place or in disjoint buffers.
#[inline]
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
unsafe fn dispatch_shuffle_rgba_bytes(
    dst: *mut u8,
    src: Option<*const u8>,
    pixels: usize,
    mask: [u8; 16],
    alpha_or: [u8; 4],
) -> usize {
    let (wide, narrow) = native_prefixes(pixels);
    let byte_len = pixels * 4;
    let mut offset = 0;
    if wide != 0 {
        offset = shuffle_rgba_bytes_avx2(dst, src, byte_len, mask, alpha_or);
    }
    if narrow != 0 {
        let tail_src = src.map(|ptr| ptr.add(offset));
        offset +=
            shuffle_rgba_bytes_ssse3(dst.add(offset), tail_src, byte_len - offset, mask, alpha_or);
    }
    debug_assert_eq!(offset / 4, wide + narrow);
    offset / 4
}

// Each lane contains four RGBA pixels. Keep twelve RGB bytes and zero the last word.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
const RGB_MASK: [u8; 16] = [0, 1, 2, 4, 5, 6, 8, 9, 10, 12, 13, 14, 128, 128, 128, 128];

/// Return the number of pixels converted. The caller provides a disjoint
/// output with room for three bytes per complete input pixel.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn rgb_avx2(dst: *mut u8, rgba: &[u8]) -> usize {
    let mask = _mm256_broadcastsi128_si256(_mm_loadu_si128(RGB_MASK.as_ptr().cast()));
    let order = _mm256_setr_epi32(0, 1, 2, 4, 5, 6, 3, 7);
    let blocks = rgba.as_chunks::<32>().0;
    for (i, block) in blocks.iter().enumerate() {
        let pixels = _mm256_loadu_si256(block.as_ptr().cast());
        // Remove the gap between the packed 12-byte halves before storing 24 bytes.
        let rgb = _mm256_permutevar8x32_epi32(_mm256_shuffle_epi8(pixels, mask), order);
        let out = dst.add(i * 24);
        _mm_storeu_si128(out.cast(), _mm256_castsi256_si128(rgb));
        _mm_storeu_si64(out.add(16), _mm256_extracti128_si256::<1>(rgb));
    }
    blocks.len() * 8
}

/// Same output contract as rgb_avx2, with four pixels per block.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "ssse3")]
unsafe fn rgb_ssse3(dst: *mut u8, rgba: &[u8]) -> usize {
    let mask = _mm_loadu_si128(RGB_MASK.as_ptr().cast());
    let blocks = rgba.as_chunks::<16>().0;
    for (i, block) in blocks.iter().enumerate() {
        let rgb = _mm_shuffle_epi8(_mm_loadu_si128(block.as_ptr().cast()), mask);
        let out = dst.add(i * 12);
        _mm_storeu_si64(out, rgb);
        _mm_storeu_si32(out.add(8), _mm_srli_si128::<8>(rgb));
    }
    blocks.len() * 4
}

/// Drop alpha for JPEG without overwriting the end of the exact-size output.
pub(crate) fn rgba_to_rgb_bytes(rgba: &[u8]) -> Vec<u8> {
    let pixels = rgba.as_chunks::<4>().0;
    let mut rgb = Vec::<[u8; 3]>::with_capacity(pixels.len());
    let out = &mut rgb.spare_capacity_mut()[..pixels.len()];
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    let done = {
        let (wide, narrow) = native_prefixes(pixels.len());
        let (avx, rest) = pixels.split_at(wide);
        let (ssse, _) = rest.split_at(narrow);
        let mut n = 0;
        if !avx.is_empty() {
            // SAFETY: The plan requires AVX2 and the allocation holds one RGB triple per pixel.
            n = unsafe { rgb_avx2(out.as_mut_ptr().cast(), avx.as_flattened()) };
        }
        if !ssse.is_empty() {
            // SAFETY: The SSSE3 slice follows the AVX2 prefix in both buffers.
            n += unsafe { rgb_ssse3(out[n..].as_mut_ptr().cast(), ssse.as_flattened()) };
        }
        debug_assert_eq!(n, wide + narrow);
        n
    };
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    let done = 0;

    for (dst, &[r, g, b, _]) in out[done..].iter_mut().zip(&pixels[done..]) {
        dst.write([r, g, b]);
    }
    // SAFETY: The vector prefix and scalar tail initialize one triple per complete pixel.
    unsafe { rgb.set_len(pixels.len()) };
    rgb.into_flattened()
}

/// Convert BGRA pixel bytes to RGBA in place, ignoring any incomplete trailing pixel.
pub(crate) fn bgra_to_rgba(pixels: &mut [u8]) {
    let pixels = pixels.as_chunks_mut::<4>().0;
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    let handled = {
        // SAFETY: The slice contains complete pixels, converted in place.
        unsafe {
            dispatch_shuffle_rgba_bytes(
                pixels.as_mut_ptr().cast(),
                None,
                pixels.len(),
                SWIZZLE_SWAP_RB,
                ALPHA_ZERO,
            )
        }
    };
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    let handled = 0;

    for chunk in &mut pixels[handled..] {
        chunk.swap(0, 2);
    }
}

/// Convert GDI BGRA pixel bytes to opaque RGBA in place, forcing alpha to 255.
pub(crate) fn bgra_to_opaque_rgba(pixels: &mut [u8]) {
    let pixels = pixels.as_chunks_mut::<4>().0;
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    let handled = {
        // SAFETY: The slice contains complete pixels, converted in place.
        unsafe {
            dispatch_shuffle_rgba_bytes(
                pixels.as_mut_ptr().cast(),
                None,
                pixels.len(),
                SWIZZLE_SWAP_RB,
                ALPHA_OPAQUE,
            )
        }
    };
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    let handled = 0;

    for pixel in &mut pixels[handled..] {
        *pixel = [pixel[2], pixel[1], pixel[0], 255];
    }
}

/// Convert one top-down RGBA row into a BGRA destination row.
#[inline]
pub(crate) fn rgba_row_to_bgra(source: &[u8], destination: &mut [u8]) {
    let source = source.as_chunks::<4>().0;
    let destination = destination.as_chunks_mut::<4>().0;
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    let handled = {
        // SAFETY: Both slices have at least the shared number of pixels and cannot alias.
        unsafe {
            dispatch_shuffle_rgba_bytes(
                destination.as_mut_ptr().cast(),
                Some(source.as_ptr().cast()),
                source.len().min(destination.len()),
                SWIZZLE_SWAP_RB,
                ALPHA_ZERO,
            )
        }
    };
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    let handled = 0;

    for (src, dst) in source[handled..].iter().zip(&mut destination[handled..]) {
        *dst = [src[2], src[1], src[0], src[3]];
    }
}

/// Pre-pack RGBA bytes (`[R, G, B, A]`) into `softbuffer`'s `0x00RRGGBB` pixel format.
pub(crate) fn pack_rgba_to_softbuffer(rgba: &[u8]) -> Vec<u32> {
    let src_pixels = rgba.as_chunks::<4>().0;
    let pixel_count = src_pixels.len();
    let mut out: Vec<u32> = Vec::with_capacity(pixel_count);
    #[cfg(all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_endian = "little"
    ))]
    let written_pixels = {
        // SAFETY: Little-endian `0x00RRGGBB` has byte layout `[B, G, R, 0]`; `out` has capacity
        // for `pixel_count` `u32` elements.
        unsafe {
            dispatch_shuffle_rgba_bytes(
                out.as_mut_ptr().cast::<u8>(),
                Some(rgba.as_ptr()),
                pixel_count,
                SWIZZLE_SWAP_RB_ZERO_ALPHA,
                ALPHA_ZERO,
            )
        }
    };
    #[cfg(not(all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_endian = "little"
    )))]
    let written_pixels = 0;

    let spare = out.spare_capacity_mut();
    for (dst, &[r, g, b, _]) in spare[written_pixels..pixel_count]
        .iter_mut()
        .zip(src_pixels[written_pixels..pixel_count].iter())
    {
        dst.write(u32::from_be_bytes([0, r, g, b]));
    }

    // SAFETY: All `pixel_count` elements (`0..written_pixels` via SIMD, rest via scalar loop) were initialized.
    unsafe {
        out.set_len(pixel_count);
    }
    out
}

/// Convert a row of packed `0x??RRGGBB` pixels directly into uninitialized opaque RGBA `[R, G, B, 255]` slots.
#[inline]
pub(crate) fn unpack_packed_row_to_opaque_rgba(
    src_row: &[u32],
    dst_row: &mut [[MaybeUninit<u8>; 4]],
) {
    let pixel_count = src_row.len().min(dst_row.len());
    #[cfg(all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_endian = "little"
    ))]
    let written_pixels = {
        // SAFETY: Little-endian `[u32]` (`0x??RRGGBB`) stores bytes `[B, G, R, ??]`, and `dst_row`
        // holds at least `pixel_count` four-byte slots.
        unsafe {
            dispatch_shuffle_rgba_bytes(
                dst_row.as_mut_ptr().cast::<u8>(),
                Some(src_row.as_ptr().cast::<u8>()),
                pixel_count,
                SWIZZLE_SWAP_RB_ZERO_ALPHA,
                ALPHA_OPAQUE,
            )
        }
    };
    #[cfg(not(all(
        any(target_arch = "x86", target_arch = "x86_64"),
        target_endian = "little"
    )))]
    let written_pixels = 0;

    for (dst_px, &px) in dst_row[written_pixels..pixel_count]
        .iter_mut()
        .zip(src_row[written_pixels..pixel_count].iter())
    {
        let [_, r, g, b] = px.to_be_bytes();
        *dst_px = [r, g, b, 255].map(MaybeUninit::new);
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    const TEST_PIXEL_COUNTS: [usize; 10] = [0, 1, 3, 4, 5, 7, 8, 9, 15, 37];

    fn sample_bytes(len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| ((i.wrapping_mul(37)).wrapping_add(11)) as u8)
            .collect()
    }

    fn sample_packed(count: usize) -> Vec<u32> {
        (0..count)
            .map(|i| {
                let b = ((i * 7 + 3) & 0xFF) as u32;
                let g = ((i * 13 + 17) & 0xFF) as u32;
                let r = ((i * 29 + 51) & 0xFF) as u32;
                let a = ((i * 41) & 0xFF) as u32;
                (a << 24) | (r << 16) | (g << 8) | b
            })
            .collect()
    }

    #[test]
    fn vector_prefixes_follow_cpu_support_and_complete_pixel_blocks() {
        for pixels in 0..=65 {
            for avx2 in [false, true] {
                for ssse3 in [false, true] {
                    let (wide, narrow) = vector_prefixes(pixels, avx2, ssse3);
                    assert_eq!(wide, if avx2 { pixels - pixels % 8 } else { 0 });
                    let remaining = pixels - wide;
                    assert_eq!(narrow, if ssse3 { remaining - remaining % 4 } else { 0 });
                }
            }
        }
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    #[test]
    fn native_shuffle_processes_every_available_block_and_leaves_the_tail_untouched() {
        let input = sample_bytes(129);
        for count in 0..=32 {
            let (wide, narrow) = vector_prefixes(
                count,
                std::arch::is_x86_feature_detected!("avx2"),
                std::arch::is_x86_feature_detected!("ssse3"),
            );
            let mut actual = [0xA5; 130];
            let mut expected = actual;
            for i in 0..wide + narrow {
                let j = 1 + 4 * i;
                expected[j..j + 4].copy_from_slice(&[input[j + 2], input[j + 1], input[j], 255]);
            }
            // SAFETY: Both unaligned buffers contain at least count complete, disjoint pixels.
            let written = unsafe {
                dispatch_shuffle_rgba_bytes(
                    actual[1..].as_mut_ptr(),
                    Some(input[1..].as_ptr()),
                    count,
                    SWIZZLE_SWAP_RB,
                    ALPHA_OPAQUE,
                )
            };
            assert_eq!(written, wide + narrow);
            assert_eq!(actual, expected, "pixels {count}");
        }
    }

    #[test]
    fn row_conversion_respects_the_shorter_slice_and_unaligned_partial_pixels() {
        let input = sample_bytes(101);
        for src_len in 0..=100 {
            for dst_len in [0, 3, 4, 15, 16, 17, 31, 32, 33, 47, 48, 65, 100] {
                let src = &input[1..][..src_len];
                let mut output = [0xA5; 102];
                let mut expected = output;
                for i in 0..src_len.min(dst_len) / 4 {
                    let j = 4 * i;
                    expected[1 + j..5 + j].copy_from_slice(&[
                        src[j + 2],
                        src[j + 1],
                        src[j],
                        src[j + 3],
                    ]);
                }
                rgba_row_to_bgra(src, &mut output[1..][..dst_len]);
                assert_eq!(output, expected, "source {src_len}, destination {dst_len}");
            }
        }
    }

    #[test]
    fn unpack_preserves_destination_pixels_outside_the_shared_range() {
        let input = sample_packed(34);
        for src_len in 0..=33 {
            for dst_len in 0..=33 {
                let mut out = [[MaybeUninit::new(0xA5); 4]; 35];
                let src = &input[1..][..src_len];
                unpack_packed_row_to_opaque_rgba(src, &mut out[1..][..dst_len]);
                // SAFETY: All bytes start initialized, and the conversion writes only initialized bytes.
                let got = out.map(|pixel| pixel.map(|byte| unsafe { byte.assume_init() }));
                let mut expected = [[0xA5; 4]; 35];
                for i in 0..src_len.min(dst_len) {
                    let [_, r, g, b] = src[i].to_be_bytes();
                    expected[1 + i] = [r, g, b, 255];
                }
                assert_eq!(got, expected, "source {src_len}, destination {dst_len}");
            }
        }
    }

    #[test]
    fn jpeg_rgb_matches_scalar_for_unaligned_rows_and_incomplete_pixels() {
        let input = sample_bytes(300);
        for offset in 0..32 {
            for len in 0..=259 {
                let src = &input[offset..offset + len];
                let expected: Vec<_> = src
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .flat_map(|p| [p[0], p[1], p[2]])
                    .collect();
                let rgb = rgba_to_rgb_bytes(src);
                assert_eq!(rgb, expected, "offset {offset}, length {len}");
                assert_eq!(rgb.capacity(), expected.len());
            }
        }
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    #[test]
    fn jpeg_simd_writes_only_the_packed_output() {
        let src = sample_bytes(132);
        let kernels = [
            (
                std::arch::is_x86_feature_detected!("avx2"),
                8,
                rgb_avx2 as unsafe fn(*mut u8, &[u8]) -> usize,
            ),
            (std::arch::is_x86_feature_detected!("ssse3"), 4, rgb_ssse3),
        ];
        for (_, width, convert) in kernels.into_iter().filter(|(supported, ..)| *supported) {
            // Vary both load and store alignment across a full AVX2 vector.
            for offset in 1..=32 {
                for count in 0..=25 {
                    let rgba = &src[offset..offset + 4 * count];
                    let mut dst = [0xA5; 112];
                    let mut expected = dst;
                    let pixels = count / width * width;
                    for i in 0..pixels {
                        let start = offset + i * 3;
                        expected[start..start + 3].copy_from_slice(&rgba[i * 4..i * 4 + 3]);
                    }
                    // SAFETY: CPU support was checked. All stores fit after the offset.
                    let written = unsafe { convert(dst[offset..].as_mut_ptr(), rgba) };
                    assert_eq!(written, pixels);
                    assert_eq!(
                        dst, expected,
                        "width {width}, count {count}, offset {offset}"
                    );
                }
            }
        }
    }

    #[test]
    fn simd_kernels_match_scalar_references_across_tail_lengths() {
        for &count in &TEST_PIXEL_COUNTS {
            let input = sample_bytes(count * 4 + 3);
            let aligned_len = count * 4;

            // 1. bgra_to_rgba
            let mut got_swap = input.clone();
            let mut exp_swap = input.clone();
            for px in exp_swap.as_chunks_mut::<4>().0 {
                px.swap(0, 2);
            }
            bgra_to_rgba(&mut got_swap);
            assert_eq!(got_swap, exp_swap, "bgra_to_rgba mismatch at count={count}");

            // 2. bgra_to_opaque_rgba
            let mut got_opaque = input.clone();
            let mut exp_opaque = input.clone();
            for px in exp_opaque.as_chunks_mut::<4>().0 {
                *px = [px[2], px[1], px[0], 255];
            }
            bgra_to_opaque_rgba(&mut got_opaque);
            assert_eq!(
                got_opaque, exp_opaque,
                "bgra_to_opaque_rgba mismatch at count={count}"
            );

            // 3. rgba_row_to_bgra
            let mut got_row = vec![0xA5u8; aligned_len];
            let mut exp_row = vec![0xA5u8; aligned_len];
            for (s, d) in input[..aligned_len]
                .as_chunks::<4>()
                .0
                .iter()
                .zip(exp_row.as_chunks_mut::<4>().0.iter_mut())
            {
                *d = [s[2], s[1], s[0], s[3]];
            }
            rgba_row_to_bgra(&input, &mut got_row);
            assert_eq!(
                got_row, exp_row,
                "rgba_row_to_bgra mismatch at count={count}"
            );

            // 4. pack_rgba_to_softbuffer
            let exp_packed: Vec<u32> = input
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&[r, g, b, _]| ((r as u32) << 16) | ((g as u32) << 8) | (b as u32))
                .collect();
            assert_eq!(
                pack_rgba_to_softbuffer(&input),
                exp_packed,
                "pack_rgba_to_softbuffer mismatch at count={count}"
            );

            // 5. unpack_packed_row_to_opaque_rgba
            let packed_src = sample_packed(count);
            let mut output = vec![[MaybeUninit::new(0xA5); 4]; count];
            unpack_packed_row_to_opaque_rgba(&packed_src, &mut output);
            // SAFETY: Even a missed write leaves initialized sentinel bytes.
            let dst_buf: Vec<_> = output
                .into_iter()
                .flatten()
                .map(|b| unsafe { b.assume_init() })
                .collect();
            let exp_unpacked: Vec<u8> = packed_src
                .iter()
                .flat_map(|&px| [(px >> 16) as u8, (px >> 8) as u8, px as u8, 255])
                .collect();
            assert_eq!(
                dst_buf, exp_unpacked,
                "unpack_packed_row_to_opaque_rgba mismatch at count={count}"
            );
        }
    }
}
