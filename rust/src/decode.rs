use std::io::Cursor;

use png::{ColorType, Transformations};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

use crate::composite::div255;

pub enum DecodedTile {
    /// Decoded into caller-provided RGBA scratch buffer; bool = true if PNG had alpha channel/tRNS
    Rgba { has_alpha_chan: bool },
    /// Unrecognized format (treated as empty/missing tile)
    Unrecognized,
}

/// Decode a PNG or JPEG tile into `rgba_out` (must be `tilesize * tilesize * 4` bytes).
pub fn decode_tile(
    data: &[u8],
    tilesize: usize,
    rgba_out: &mut [u8],
    url: &str,
) -> Result<DecodedTile, String> {
    if data.len() >= 4 && &data[..4] == b"\x89PNG" {
        let has_alpha_chan = decode_png(data, tilesize, rgba_out, url)?;
        Ok(DecodedTile::Rgba { has_alpha_chan })
    } else if data.len() >= 2 && data[0] == 0xFF && data[1] == 0xD8 {
        decode_jpeg(data, tilesize, rgba_out, url)?;
        Ok(DecodedTile::Rgba {
            has_alpha_chan: false,
        })
    } else {
        if !data.is_empty() {
            eprintln!("Don't recognize file format: {url}");
        }
        Ok(DecodedTile::Unrecognized)
    }
}

fn decode_png(data: &[u8], tilesize: usize, rgba_out: &mut [u8], url: &str) -> Result<bool, String> {
    let mut decoder = png::Decoder::new(Cursor::new(data));
    decoder.set_transformations(Transformations::EXPAND | Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("PNG error {url}: {e}"))?;

    let info = reader.info();
    if info.width as usize != tilesize || info.height as usize != tilesize {
        return Err(format!(
            "Got {}x{} tile, not {tilesize} ({url})",
            info.width, info.height
        ));
    }

    let (out_ct, _) = reader.output_color_type();
    let has_alpha_chan = matches!(out_ct, ColorType::Rgba | ColorType::GrayscaleAlpha);

    let expected_bytes = reader
        .output_buffer_size()
        .ok_or_else(|| format!("PNG error {url}: buffer size overflow"))?;

    match out_ct {
        ColorType::Rgba => {
            reader
                .next_frame(rgba_out)
                .map_err(|e| format!("PNG error {url}: {e}"))?;
        }
        ColorType::Rgb => {
            // Decode in-place into front 3/4 of rgba_out, then widen backwards in place!
            reader
                .next_frame(&mut rgba_out[..expected_bytes])
                .map_err(|e| format!("PNG error {url}: {e}"))?;
            let pixels = tilesize * tilesize;
            for i in (0..pixels).rev() {
                let r = rgba_out[i * 3];
                let g = rgba_out[i * 3 + 1];
                let b = rgba_out[i * 3 + 2];
                rgba_out[i * 4] = r;
                rgba_out[i * 4 + 1] = g;
                rgba_out[i * 4 + 2] = b;
                rgba_out[i * 4 + 3] = 255;
            }
        }
        ColorType::GrayscaleAlpha => {
            reader
                .next_frame(&mut rgba_out[..expected_bytes])
                .map_err(|e| format!("PNG error {url}: {e}"))?;
            let pixels = tilesize * tilesize;
            for i in (0..pixels).rev() {
                let v = rgba_out[i * 2];
                let a = rgba_out[i * 2 + 1];
                rgba_out[i * 4] = v;
                rgba_out[i * 4 + 1] = v;
                rgba_out[i * 4 + 2] = v;
                rgba_out[i * 4 + 3] = a;
            }
        }
        ColorType::Grayscale => {
            reader
                .next_frame(&mut rgba_out[..expected_bytes])
                .map_err(|e| format!("PNG error {url}: {e}"))?;
            let pixels = tilesize * tilesize;
            for i in (0..pixels).rev() {
                let v = rgba_out[i];
                rgba_out[i * 4] = v;
                rgba_out[i * 4 + 1] = v;
                rgba_out[i * 4 + 2] = v;
                rgba_out[i * 4 + 3] = 255;
            }
        }
        ColorType::Indexed => {
            return Err(format!("PNG error {url}: unexpected unexpanded indexed color"));
        }
    }

    Ok(has_alpha_chan)
}

fn decode_jpeg(data: &[u8], tilesize: usize, rgba_out: &mut [u8], url: &str) -> Result<(), String> {
    let opts = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::RGBA)
        .set_max_width(tilesize)
        .set_max_height(tilesize);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(data), opts);
    decoder
        .decode_headers()
        .map_err(|e| format!("JPEG error {url}: {e}"))?;

    let (w, h) = decoder
        .dimensions()
        .ok_or_else(|| format!("JPEG error {url}: missing dimensions"))?;
    if w != tilesize || h != tilesize {
        return Err(format!("Got {w}x{h} tile, not {tilesize} ({url})"));
    }

    let in_cs = decoder.input_colorspace();
    if matches!(in_cs, Some(ColorSpace::CMYK) | Some(ColorSpace::YCCK)) {
        let mut cmyk_dec = JpegDecoder::new_with_options(
            ZCursor::new(data),
            DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::CMYK),
        );
        cmyk_dec
            .decode_into(rgba_out)
            .map_err(|e| format!("JPEG error {url}: {e}"))?;
        // zune-jpeg handles Adobe marker YCCK/CMYK decoding into CMYK channels
        for px in rgba_out.chunks_exact_mut(4) {
            let c = px[0] as u32;
            let m = px[1] as u32;
            let y = px[2] as u32;
            let k = px[3] as u32;
            px[0] = div255(c * k) as u8;
            px[1] = div255(m * k) as u8;
            px[2] = div255(y * k) as u8;
            px[3] = 255;
        }
        return Ok(());
    }

    decoder
        .decode_into(rgba_out)
        .map_err(|e| format!("JPEG error {url}: {e}"))?;
    Ok(())
}
