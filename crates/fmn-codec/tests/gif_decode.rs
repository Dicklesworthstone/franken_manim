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
fn skipped_extensions_follow_their_graphic_control_scope() {
    let original = hex(INTERLACED);
    let descriptor = original.windows(3).position(|b| b == [0x2c, 2, 0]).unwrap();

    // Each extension sits between the GCE and the image. Rendering blocks
    // consume its transparency, even when their label is unfamiliar.
    for (extension, retains_transparency) in [
        (b"\x21\xfe\x03abc\x00".as_slice(), true), // comment
        (b"\x21\xff\x0bNETSCAPE2.0\x03\x01\x00\x00\x00", true), // application
        (b"\x21\x80\x01a\x00", true),              // unknown control
        (
            b"\x21\x01\x0c\x00\x00\x00\x00\x04\x00\x04\x00\x01\x01\x01\x00\x01a\x00",
            false,
        ), // plain text
        (b"\x21\x02\x01a\x00", false),             // unknown graphic-rendering extension
    ] {
        let mut bytes = original.clone();
        bytes.splice(descriptor..descriptor, extension.iter().copied());
        let decoded = decode_gif(&bytes, bytes.len() as u64, 55).unwrap();
        // First pixel of the subrectangle uses palette index 0, named in the GCE.
        let pixel = (decoded.width as usize + 2) * 4;
        let expected = if retains_transparency {
            [0; 4]
        } else {
            [0, 255, 15, 255]
        };
        assert_eq!(
            &decoded.rgba[pixel..pixel + 4],
            &expected,
            "label {:#x}",
            extension[1]
        );
    }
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

fn animation_fixture() -> Vec<u8> {
    // Independent three-pixel logical screen with black/red/green/blue palette.
    let mut out = b"GIF89a\x03\0\x01\0\x81\0\0".to_vec();
    out.extend_from_slice(&[0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255]);
    out.extend_from_slice(b"\x21\xff\x0bNETSCAPE2.0\x03\x01\x05\x00\x00");
    for (left, width, disposal, delay, indices) in [
        (0, 3, 1, 7, &[1, 1, 1][..]),
        (0, 2, 3, 3, &[0, 2][..]), // transparent red overlay then restore prior red
        (2, 1, 2, 9, &[3][..]),    // blue at right, clear to opaque black
        (0, 1, 1, 0, &[2][..]),
    ] {
        out.extend_from_slice(&[
            0x21,
            0xf9,
            4,
            (disposal << 2) | u8::from(disposal == 3),
            delay,
            0,
            0,
            0,
        ]);
        out.extend_from_slice(&[0x2c, left, 0, 0, 0, width, 0, 1, 0, 0, 2]);
        // Clear before each literal so every code is three bits wide.
        let mut bits = 0u32;
        let mut count = 0;
        for &index in indices {
            bits |= (4 | (u32::from(index as u8) << 3)) << count;
            count += 6;
        }
        bits |= 5 << count;
        let bytes = (count + 3usize).div_ceil(8);
        out.push(bytes as u8);
        out.extend_from_slice(&bits.to_le_bytes()[..bytes]);
        out.push(0);
    }
    out.push(0x3b);
    out
}

#[test]
fn animated_disposal_transparency_delays_and_loop_extension() {
    let bytes = animation_fixture();
    let animation = fmn_codec::decode_gif_animation(&bytes, 1024, 3, 4, 12).unwrap();
    assert_eq!(
        (animation.width, animation.height, animation.repeat_count),
        (3, 1, Some(5))
    );
    let red = [255, 0, 0, 255];
    let green = [0, 255, 0, 255];
    let blue = [0, 0, 255, 255];
    let black = [0, 0, 0, 255];
    for (frame, (delay, pixels)) in animation.frames.iter().zip([
        (7, [red, red, red]),
        (3, [red, green, red]),
        (9, [red, red, blue]),
        (0, [green, red, black]),
    ]) {
        assert_eq!(frame.delay_cs, delay);
        assert_eq!(frame.rgba, pixels.concat());
    }
    assert_eq!(animation.frames.len(), 4);
    assert_eq!(
        decode_gif(&bytes, 1024, 3).unwrap().rgba,
        animation.frames[0].rgba
    );
}

#[test]
fn animation_requires_trailer_and_charges_every_full_display_frame() {
    let bytes = animation_fixture();
    assert_eq!(
        fmn_codec::decode_gif_animation(&bytes, 1024, 3, 3, 12),
        Err(GifDecodeError::FrameLimit)
    );
    assert_eq!(
        fmn_codec::decode_gif_animation(&bytes, 1024, 3, 4, 11),
        Err(GifDecodeError::PixelLimit)
    );
    let truncated = &bytes[..bytes.len() - 1];
    assert_eq!(
        fmn_codec::decode_gif_animation(truncated, 1024, 3, 4, 12),
        Err(GifDecodeError::Truncated)
    );
    assert!(decode_gif(truncated, 1024, 3).is_ok());
}
