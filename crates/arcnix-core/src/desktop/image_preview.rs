//! Bound the work requested of the WebView before publishing an image asset.
//! The limits describe pixels and frames, not browser working-set guarantees.
use std::io::Cursor;

use anyhow::{Context, Result, ensure};

use super::desktop_customization::WallpaperImage;

// Allow an 8K canvas. Budget composited animation frames at full canvas size,
// even for small update rectangles. Looping reuses the same sequence.
const MAX_SIDE: u32 = 16384;
const MAX_PIXELS: u64 = 32 * 1024 * 1024;
const MAX_ANIMATED_PIXELS: u64 = 64 * 1024 * 1024;
const MAX_FRAMES: u32 = 512;

pub fn check(image: &WallpaperImage) -> Result<()> {
    let (width, height, frames) =
        metadata(&image.bytes, image.mime).context("Could not decode this image.")?;
    ensure!(
        width > 0 && height > 0 && frames > 0,
        "Could not decode this image."
    );
    let pixels = u64::from(width) * u64::from(height);
    ensure!(
        width <= MAX_SIDE && height <= MAX_SIDE && pixels <= MAX_PIXELS,
        "Image too large to preview ({width} x {height})."
    );
    ensure!(
        frames <= MAX_FRAMES && pixels * u64::from(frames) <= MAX_ANIMATED_PIXELS,
        "Animation too large to preview ({frames} frames at {width} x {height})."
    );
    Ok(())
}

fn metadata(bytes: &[u8], mime: &str) -> Result<(u32, u32, u32)> {
    let cursor = Cursor::new(bytes);
    match mime {
        "image/png" => {
            let mut decoder = png::Decoder::new(cursor);
            decoder.set_ignore_text_chunk(true);
            decoder.set_ignore_iccp_chunk(true);
            let reader = decoder.read_info()?;
            let info = reader.info();
            Ok((
                info.width,
                info.height,
                info.animation_control.as_ref().map_or(1, |a| a.num_frames),
            ))
        }
        "image/gif" => {
            let mut options = gif::DecodeOptions::new();
            options.check_frame_consistency(true);
            options.skip_frame_decoding(true);
            let mut decoder = options.read_info(cursor)?;
            let mut frames = 0;
            while frames <= MAX_FRAMES && decoder.next_frame_info()?.is_some() {
                frames += 1;
            }
            Ok((decoder.width().into(), decoder.height().into(), frames))
        }
        "image/webp" => {
            let decoder = image_webp::WebPDecoder::new(cursor)?;
            let (w, h) = decoder.dimensions();
            Ok((w, h, decoder.num_frames().max(1)))
        }
        "image/avif" => avif(bytes).context("Invalid AVIF metadata"),
        _ => {
            let format =
                image::ImageFormat::from_mime_type(mime).context("Invalid image format")?;
            let (w, h) = image::ImageReader::with_format(cursor, format).into_dimensions()?;
            Ok((w, h, 1))
        }
    }
}

// AVIF is decoded only by the WebView. Inspect the bounded ISO box hierarchy
// for spatial extents and sequence sample counts, skipping compressed data.
fn avif(bytes: &[u8]) -> Option<(u32, u32, u32)> {
    fn number(bytes: &[u8]) -> Option<u32> {
        Some(u32::from_be_bytes(bytes.first_chunk().copied()?))
    }
    #[derive(Default)]
    struct Extents {
        width: u32,
        height: u32,
        frames: u32,
        sequence: bool,
    }

    fn visit(mut bytes: &[u8], depth: u8, out: &mut Extents) -> Option<()> {
        if depth > 8 {
            return None;
        }
        while !bytes.is_empty() {
            let (len, header) = match number(bytes)? {
                0 => (bytes.len(), 8),
                1 => (
                    usize::try_from(u64::from_be_bytes(bytes.get(8..16)?.try_into().ok()?)).ok()?,
                    16,
                ),
                n => (n as usize, 8),
            };
            let body = bytes.get(header..len)?;
            match bytes.get(4..8)? {
                b"meta" => visit(body.get(4..)?, depth + 1, out)?,
                b"iprp" | b"ipco" | b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" => {
                    visit(body, depth + 1, out)?
                }
                b"ispe" => {
                    out.width = out.width.max(number(body.get(4..)?)?);
                    out.height = out.height.max(number(body.get(8..)?)?);
                }
                b"tkhd" => {
                    let tail = body.get(body.len().checked_sub(8)?..)?;
                    out.width = out.width.max(number(tail)? >> 16);
                    out.height = out.height.max(number(&tail[4..])? >> 16);
                    out.sequence = true;
                }
                b"stsz" | b"stz2" => out.frames = out.frames.max(number(body.get(8..)?)?),
                b"moof" => return None, // Fragmented sequences lack a complete sample table.
                _ => {}
            }
            bytes = bytes.get(len..)?;
        }
        Some(())
    }
    let mut out = Extents::default();
    visit(bytes, 0, &mut out)?;
    if out.sequence && out.frames == 0 {
        return None;
    }
    Some((out.width, out.height, out.frames.max(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview(mime: &'static str, bytes: Vec<u8>) -> Result<()> {
        check(&WallpaperImage {
            mime,
            bytes,
            path: String::new(),
        })
    }

    #[test]
    fn static_formats_and_large_canvas() {
        for format in [
            image::ImageFormat::Jpeg,
            image::ImageFormat::Bmp,
            image::ImageFormat::Png,
            image::ImageFormat::WebP,
        ] {
            let mut encoded = Cursor::new(Vec::new());
            image::DynamicImage::new_rgb8(8, 6)
                .write_to(&mut encoded, format)
                .unwrap();
            preview(format.to_mime_type(), encoded.into_inner()).unwrap();
        }
        let mut encoded = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(MAX_SIDE + 1, 1)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        assert!(
            preview("image/png", encoded.into_inner())
                .unwrap_err()
                .to_string()
                .contains("Image too large")
        );
        assert!(preview("image/png", vec![]).is_err());
    }

    #[test]
    fn gif_update_rectangles_are_charged_as_full_canvas() {
        let gif = |width: u16, height: u16, frames: u32| {
            let mut bytes = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff".to_vec();
            bytes[6..8].copy_from_slice(&width.to_le_bytes());
            bytes[8..10].copy_from_slice(&height.to_le_bytes());
            for _ in 0..frames {
                bytes.extend_from_slice(
                    b"\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02\x44\x01\x00",
                );
            }
            bytes.push(0x3b);
            preview("image/gif", bytes)
        };
        gif(8192, 4096, 2).unwrap();
        assert!(gif(8192, 4096, 3).is_err());
        assert!(gif(8192, 4097, 1).is_err());
        gif(1, 1, MAX_FRAMES).unwrap();
        assert!(gif(1, 1, MAX_FRAMES + 1).is_err());
    }

    #[test]
    fn apng_checks_declared_frame_count_before_pixels() {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
            encoder.set_animated(MAX_FRAMES + 1, 0).unwrap();
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&[1])
                .unwrap();
        }
        assert!(
            preview("image/png", bytes)
                .unwrap_err()
                .to_string()
                .contains("Animation too large")
        );
    }

    #[test]
    fn encoded_animations_count_frames_not_tracks_or_repetitions() {
        use super::super::desktop_customization::read_image;

        // Both loop forever. AVIF carries a second track for alpha, but each
        // pair of samples produces only one composited frame.
        let fixtures: [(&str, &[u8], &[u8]); 2] = [
            (
                "/alpha.avif",
                include_bytes!("../../tests/fixtures/animation/alpha-512.avif"),
                include_bytes!("../../tests/fixtures/animation/alpha-513.avif"),
            ),
            (
                "/alpha.webp",
                include_bytes!("../../tests/fixtures/animation/alpha-512.webp"),
                include_bytes!("../../tests/fixtures/animation/alpha-513.webp"),
            ),
        ];
        for (path, allowed, excess) in fixtures {
            for (data, frames) in [(allowed, 512), (excess, 513)] {
                let image = read_image(path, |_| Ok(data.to_vec())).unwrap();
                assert_eq!(
                    metadata(data, image.mime).unwrap(),
                    (16, 8, frames),
                    "{path}"
                );
                if frames == 512 {
                    check(&image).unwrap();
                } else {
                    assert_eq!(
                        check(&image).unwrap_err().to_string(),
                        "Animation too large to preview (513 frames at 16 x 8)."
                    );
                }
            }
        }
    }

    #[test]
    fn avif_bounds_nested_properties_and_sample_tables() {
        fn atom(tag: &[u8; 4], body: &[u8]) -> Vec<u8> {
            [&((8 + body.len()) as u32).to_be_bytes()[..], tag, body].concat()
        }
        let size = atom(b"ispe", b"\0\0\0\0\0\0\x20\0\0\0\x10\0");
        let mut bytes = atom(
            b"meta",
            &[vec![0; 4], atom(b"iprp", &atom(b"ipco", &size))].concat(),
        );
        preview("image/avif", bytes.clone()).unwrap();
        bytes.extend(atom(b"moov", &atom(b"stsz", b"\0\0\0\0\0\0\0\0\0\0\0\x03")));
        assert!(preview("image/avif", bytes.clone()).is_err());
        bytes.truncate(bytes.len() - 1);
        assert!(avif(&bytes).is_none());
    }
}
