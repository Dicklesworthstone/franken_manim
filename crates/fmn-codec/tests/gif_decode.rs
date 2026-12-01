//! First-frame GIF ingress, independently encoded fixtures and native round trips.

use fmn_codec::{GifDecodeError, decode_gif, encode_gif};

// Pillow indexed raster; descriptor placed at (2, 1), with rows encoded in
// GIF's 0,4,2,6,1,3,5,7 pass order. The logical screen includes empty margins.
const INTERLACED: &str = "47494638396105000b0083000000ff0f01fe0e02fd0d03fc0c04fb0b05fa0a06f90907f80808f70700000000000000000000000000000000000000000021f90401000000002c0200010002000800400815000104005000c00000070008004000800100080202003b";

fn hex(s: &str) -> Vec<u8> {
    s.as_bytes()
        .chunks_exact(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

#[test]
fn interlaced_subrectangle_has_correct_rows_offsets_and_transparency() {
    let bytes = hex(INTERLACED);
    let image = decode_gif(&bytes, bytes.len() as u64, 55).unwrap();
    assert_eq!((image.width, image.height), (5, 11));
    for y in 0..11 {
        for x in 0..5 {
            let expected = if x == 3 && (1..=8).contains(&y) {
                [y as u8, 255 - y as u8, y as u8 ^ 15, 255]
            } else {
                [0, 0, 0, 0]
            };
            let start = (5 * y + x) * 4;
            assert_eq!(&image.rgba[start..start + 4], &expected);
        }
    }
    let mut opaque = bytes;
    opaque[64] = 0; // no transparent index in the graphic control extension
    assert_eq!(
        &decode_gif(&opaque, 1000, 55).unwrap().rgba[..4],
        &[0, 255, 15, 255]
    );
}

#[test]
fn native_animation_with_local_tables_decodes_only_its_first_raster() {
    let mut random = 12345u32;
    let mut first = Vec::new();
    for _ in 0..256 * 193 {
        random = random.wrapping_mul(1664525).wrapping_add(1013904223);
        let c = (random >> 26) as u8;
        first.extend([c, 255 - c, c, 255]);
    }
    let second = vec![0; first.len()];
    let bytes = encode_gif(256, 193, &[&first, &second], (24, 1), true).unwrap();
    let decoded = decode_gif(&bytes, bytes.len() as u64, 256 * 193).unwrap();
    assert_eq!(decoded.rgba, first);
}

#[test]
fn input_limits_and_damaged_frames_return_typed_refusals() {
    let bytes = hex(INTERLACED);
    assert_eq!(decode_gif(&bytes, 10, 55), Err(GifDecodeError::InputLimit));
    assert_eq!(
        decode_gif(&bytes, 1000, 54),
        Err(GifDecodeError::PixelLimit)
    );
    // All prefixes preceding the end of the first image-data chain are incomplete.
    for end in 0..bytes.len() - 2 {
        assert!(decode_gif(&bytes[..end], 1000, 55).is_err(), "prefix {end}");
    }
    let mut damaged = bytes.clone();
    damaged[70] = 5; // descriptor overflows screen
    assert!(matches!(
        decode_gif(&damaged, 1000, 55),
        Err(GifDecodeError::Invalid(_))
    ));
    // The original literal stream emits 16 pixels. It cannot fit one row.
    damaged = bytes;
    damaged[76] = 1;
    assert!(matches!(
        decode_gif(&damaged, 1000, 55),
        Err(GifDecodeError::Invalid(_))
    ));
}
