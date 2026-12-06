use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use rayon::prelude::*;

pub const TIFF_TILE: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TiffCompression {
    None,
    Lzw,
    Deflate,
    Zstd,
}

impl TiffCompression {
    pub fn tag_value(self) -> u16 {
        match self {
            TiffCompression::None => 1,
            TiffCompression::Lzw => 5,
            TiffCompression::Deflate => 8,
            TiffCompression::Zstd => 50000,
        }
    }
}

/// Fast hash-table TIFF 6.0 LZW encoder (MSB-first, early-change).
struct LzwEncoder {
    keys: [u32; 8192],
    codes: [u16; 8192],
    epoch: u32,
}

impl LzwEncoder {
    fn new() -> Self {
        Self {
            keys: [0u32; 8192],
            codes: [0u16; 8192],
            epoch: 0,
        }
    }

    fn reset(&mut self) {
        self.epoch = (self.epoch + 1) & 0xFFF;
        if self.epoch == 0 {
            self.keys.fill(0);
            self.epoch = 1;
        }
    }

    fn compress(&mut self, src: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(src.len() / 2 + 1024);
        let mut bitbuf: u64 = 0;
        let mut nbits: u32 = 0;

        #[inline(always)]
        fn emit(out: &mut Vec<u8>, bitbuf: &mut u64, nbits: &mut u32, code: u32, width: u32) {
            *bitbuf = (*bitbuf << width) | (code as u64);
            *nbits += width;
            while *nbits >= 8 {
                *nbits -= 8;
                out.push((*bitbuf >> *nbits) as u8);
            }
        }

        let mut bits: u32 = 9;
        let mut next_code: u32 = 258;
        self.reset();
        emit(&mut out, &mut bitbuf, &mut nbits, 256, 9); // CLEAR

        if src.is_empty() {
            emit(&mut out, &mut bitbuf, &mut nbits, 257, 9);
            if nbits > 0 {
                out.push((bitbuf << (8 - nbits)) as u8);
            }
            return out;
        }

        let mut prefix: u32 = src[0] as u32;
        let mut gen_shifted: u32 = self.epoch << 20;

        for &byte in &src[1..] {
            let c = byte as u32;
            let key = gen_shifted | (prefix << 8) | c;
            let mut slot = (((prefix << 5) ^ c ^ (prefix >> 3)) & 8191) as usize;

            let mut found = false;
            loop {
                let k = self.keys[slot];
                if k == key {
                    prefix = self.codes[slot] as u32;
                    found = true;
                    break;
                }
                if (k >> 20) != self.epoch {
                    break;
                }
                slot = (slot + 1) & 8191;
            }
            if found {
                continue;
            }

            emit(&mut out, &mut bitbuf, &mut nbits, prefix, bits);
            self.keys[slot] = key;
            self.codes[slot] = next_code as u16;
            next_code += 1;

            match next_code {
                512 => bits = 10,
                1024 => bits = 11,
                2048 => bits = 12,
                4094 => {
                    emit(&mut out, &mut bitbuf, &mut nbits, 256, 12);
                    next_code = 258;
                    bits = 9;
                    self.reset();
                    gen_shifted = self.epoch << 20;
                }
                _ => {}
            }
            prefix = c;
        }

        emit(&mut out, &mut bitbuf, &mut nbits, prefix, bits);
        emit(&mut out, &mut bitbuf, &mut nbits, 257, bits); // EOI
        if nbits > 0 {
            out.push((bitbuf << (8 - nbits)) as u8);
        }
        out
    }
}

/// TIFF 6.0 MSB-first early-change LZW decoder (used only on rare RGB->RGBA mid-stream upgrade).
fn tiff_lzw_decompress(src: &[u8], expected_len: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(expected_len);
    let mut bit_pos: usize = 0;
    let total_bits = src.len() * 8;

    let read_code = |bit_pos: &mut usize, width: usize| -> Option<u16> {
        if *bit_pos + width > total_bits {
            return None;
        }
        let mut val: u32 = 0;
        let mut rem = width;
        while rem > 0 {
            let byte_idx = *bit_pos >> 3;
            let bit_off = *bit_pos & 7;
            let take = rem.min(8 - bit_off);
            let shift = 8 - bit_off - take;
            let mask = ((1u32 << take) - 1) as u8;
            let bits = (src[byte_idx] >> shift) & mask;
            val = (val << take) | (bits as u32);
            *bit_pos += take;
            rem -= take;
        }
        Some(val as u16)
    };

    let mut prefix = [0u16; 4096];
    let mut suffix = [0u8; 4096];
    let mut stack = [0u8; 4096];

    let mut bits = 9usize;
    let mut next_code = 258u16;
    let mut old_code: Option<u16> = None;

    while let Some(code) = read_code(&mut bit_pos, bits) {
        if code == 256 {
            bits = 9;
            next_code = 258;
            old_code = None;
            continue;
        }
        if code == 257 {
            break;
        }

        let mut sp = 0usize;
        let first_char: u8;
        if let Some(prev) = old_code {
            let mut cur = code;
            if cur >= next_code {
                if cur > next_code {
                    return Err("Corrupt LZW stream".to_string());
                }
                // KwKwK case
                let mut walk = prev;
                while walk >= 256 {
                    walk = prefix[walk as usize];
                }
                stack[sp] = walk as u8;
                sp += 1;
                cur = prev;
            }
            while cur >= 256 {
                stack[sp] = suffix[cur as usize];
                sp += 1;
                cur = prefix[cur as usize];
            }
            first_char = cur as u8;
            stack[sp] = first_char;
            sp += 1;

            if next_code < 4096 {
                prefix[next_code as usize] = prev;
                suffix[next_code as usize] = first_char;
                next_code += 1;
                match next_code {
                    511 => bits = 10,
                    1023 => bits = 11,
                    2047 => bits = 12,
                    _ => {}
                }
            }
        } else {
            if code >= 256 {
                return Err("Invalid initial LZW code".to_string());
            }
            first_char = code as u8;
            stack[sp] = first_char;
            sp += 1;
        }

        while sp > 0 {
            sp -= 1;
            out.push(stack[sp]);
        }
        old_code = Some(code);
    }

    Ok(out)
}

fn compress_tile(
    band_rgba: &[u8],
    width: usize,
    band_rows: usize,
    tx_px: usize,
    spp: usize,
    compression: TiffCompression,
    level: Option<i32>,
) -> Result<Vec<u8>, String> {
    let tilebytes = TIFF_TILE * TIFF_TILE * spp;
    let rowbytes = TIFF_TILE * spp;
    let cols = (width - tx_px).min(TIFF_TILE);
    let nrows = band_rows.min(TIFF_TILE);

    let mut raw = vec![0u8; tilebytes];
    for r in 0..nrows {
        let s_off = (r * width + tx_px) * 4;
        let src = &band_rgba[s_off..s_off + cols * 4];
        let dst = &mut raw[r * rowbytes..r * rowbytes + cols * spp];
        if spp == 4 {
            dst.copy_from_slice(src);
        } else {
            for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(3)) {
                d[0] = s[0];
                d[1] = s[1];
                d[2] = s[2];
            }
        }
    }

    if compression == TiffCompression::None {
        return Ok(raw);
    }

    // Horizontal differencing predictor (TIFF PREDICTOR = 2)
    for r in 0..TIFF_TILE {
        let row = &mut raw[r * rowbytes..(r + 1) * rowbytes];
        for i in (spp..rowbytes).rev() {
            row[i] = row[i].wrapping_sub(row[i - spp]);
        }
    }

    match compression {
        TiffCompression::None => unreachable!(),
        TiffCompression::Lzw => {
            let mut enc = LzwEncoder::new();
            Ok(enc.compress(&raw))
        }
        TiffCompression::Deflate => {
            let lvl = level.unwrap_or(6) as u32;
            let mut enc = ZlibEncoder::new(Vec::with_capacity(tilebytes / 2), Compression::new(lvl));
            enc.write_all(&raw)
                .map_err(|e| format!("TIFF deflate error: {e}"))?;
            enc.finish().map_err(|e| format!("TIFF deflate finish: {e}"))
        }
        TiffCompression::Zstd => {
            let lvl = level.unwrap_or(9);
            zstd::bulk::compress(&raw, lvl).map_err(|e| format!("TIFF zstd error: {e}"))
        }
    }
}

fn decompress_rgb_tile(
    comp: &[u8],
    compression: TiffCompression,
) -> Result<Vec<u8>, String> {
    let tilebytes = TIFF_TILE * TIFF_TILE * 3;
    let mut raw = match compression {
        TiffCompression::None => comp.to_vec(),
        TiffCompression::Lzw => tiff_lzw_decompress(comp, tilebytes)?,
        TiffCompression::Deflate => {
            let mut dec = ZlibDecoder::new(comp);
            let mut out = Vec::with_capacity(tilebytes);
            dec.read_to_end(&mut out)
                .map_err(|e| format!("TIFF deflate decode: {e}"))?;
            out
        }
        TiffCompression::Zstd => {
            zstd::bulk::decompress(comp, tilebytes).map_err(|e| format!("TIFF zstd decode: {e}"))?
        }
    };

    if raw.len() < tilebytes {
        raw.resize(tilebytes, 0);
    }

    if compression != TiffCompression::None {
        let rowbytes = TIFF_TILE * 3;
        for r in 0..TIFF_TILE {
            let row = &mut raw[r * rowbytes..(r + 1) * rowbytes];
            for i in 3..rowbytes {
                row[i] = row[i].wrapping_add(row[i - 3]);
            }
        }
    }
    Ok(raw)
}

#[derive(Clone, Copy)]
struct IfdEntry {
    tag: u16,
    typ: u16,
    count: u64,
    /// Inline value bytes (up to 4 for Classic TIFF, up to 8 for BigTIFF) or offset
    val: [u8; 8],
}

pub struct GeoTiffWriter {
    file: Option<BufWriter<File>>,
    outfile: PathBuf,
    width: usize,
    height: usize,
    pub spp: usize,
    bigtiff: bool,
    compression: TiffCompression,
    level: Option<i32>,
    px: f64,
    py: f64,
    minx: f64,
    maxy: f64,
    ntx: usize,
    nty: usize,
    tile_offsets: Vec<u64>,
    tile_counts: Vec<u64>,
    cursor: u64,
    bands_written: usize,
}

impl GeoTiffWriter {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        outfile: &Path,
        width: usize,
        height: usize,
        spp: usize,
        compression: TiffCompression,
        level: Option<i32>,
        px: f64,
        py: f64,
        minx: f64,
        maxy: f64,
    ) -> Result<Self, String> {
        let bigtiff = (width as u64) * (height as u64) * (spp as u64) >= 4_000_000_000;
        let f = File::create(outfile).map_err(|e| format!("TIF failure (open {}): {e}", outfile.display()))?;
        let mut bw = BufWriter::with_capacity(256 * 1024, f);

        let cursor: u64;
        if bigtiff {
            // BigTIFF little-endian header: "II", 43, offset_size=8, reserved=0, ifd_offset=0 (patched later)
            let mut hdr = [0u8; 16];
            hdr[0] = b'I';
            hdr[1] = b'I';
            hdr[2..4].copy_from_slice(&43u16.to_le_bytes());
            hdr[4..6].copy_from_slice(&8u16.to_le_bytes());
            hdr[6..8].copy_from_slice(&0u16.to_le_bytes());
            hdr[8..16].copy_from_slice(&0u64.to_le_bytes());
            bw.write_all(&hdr).map_err(|e| format!("TIFF header write: {e}"))?;
            cursor = 16;
        } else {
            // Classic TIFF little-endian header: "II", 42, ifd_offset=0 (patched later)
            let mut hdr = [0u8; 8];
            hdr[0] = b'I';
            hdr[1] = b'I';
            hdr[2..4].copy_from_slice(&42u16.to_le_bytes());
            hdr[4..8].copy_from_slice(&0u32.to_le_bytes());
            bw.write_all(&hdr).map_err(|e| format!("TIFF header write: {e}"))?;
            cursor = 8;
        }

        let ntx = width.div_ceil(TIFF_TILE);
        let nty = height.div_ceil(TIFF_TILE);
        let total_tiles = ntx * nty;

        Ok(Self {
            file: Some(bw),
            outfile: outfile.to_path_buf(),
            width,
            height,
            spp,
            bigtiff,
            compression,
            level,
            px,
            py,
            minx,
            maxy,
            ntx,
            nty,
            tile_offsets: vec![0u64; total_tiles],
            tile_counts: vec![0u64; total_tiles],
            cursor,
            bands_written: 0,
        })
    }

    pub fn write_band(
        &mut self,
        pool: &rayon::ThreadPool,
        band_rgba: &[u8],
        band_idx: usize,
        rows: usize,
    ) -> Result<(), String> {
        let width = self.width;
        let spp = self.spp;
        let compression = self.compression;
        let level = self.level;
        let ntx = self.ntx;

        let tiles: Vec<Result<Vec<u8>, String>> = pool.install(|| {
            (0..ntx)
                .into_par_iter()
                .map(|i| compress_tile(band_rgba, width, rows, i * TIFF_TILE, spp, compression, level))
                .collect()
        });

        let bw = self.file.as_mut().unwrap();
        let base_tid = band_idx * ntx;
        for (i, res) in tiles.into_iter().enumerate() {
            let comp = res?;
            let tid = base_tid + i;
            self.tile_offsets[tid] = self.cursor;
            self.tile_counts[tid] = comp.len() as u64;
            bw.write_all(&comp).map_err(|e| format!("TIFF tile write: {e}"))?;
            self.cursor += comp.len() as u64;
        }
        self.bands_written += 1;
        Ok(())
    }

    pub fn finish(&mut self) -> Result<(), String> {
        let Some(mut bw) = self.file.take() else {
            return Ok(());
        };

        // Align cursor to 8 bytes before out-of-line tag payloads
        let pad = ((8 - (self.cursor & 7)) & 7) as usize;
        if pad > 0 {
            bw.write_all(&[0u8; 8][..pad]).map_err(|e| format!("TIFF pad: {e}"))?;
            self.cursor += pad as u64;
        }

        let bigtiff = self.bigtiff;
        let inline_max: usize = if bigtiff { 8 } else { 4 };

        let mut entries: Vec<IfdEntry> = Vec::with_capacity(20);

        let mut add_entry = |bw: &mut BufWriter<File>,
                             cursor: &mut u64,
                             tag: u16,
                             typ: u16,
                             count: u64,
                             raw_bytes: &[u8]|
         -> io::Result<()> {
            let mut val = [0u8; 8];
            if raw_bytes.len() <= inline_max {
                val[..raw_bytes.len()].copy_from_slice(raw_bytes);
            } else {
                let off = *cursor;
                bw.write_all(raw_bytes)?;
                *cursor += raw_bytes.len() as u64;
                if *cursor & 1 != 0 {
                    bw.write_all(&[0u8])?;
                    *cursor += 1;
                }
                if bigtiff {
                    val.copy_from_slice(&off.to_le_bytes());
                } else {
                    val[..4].copy_from_slice(&(off as u32).to_le_bytes());
                }
            }
            entries.push(IfdEntry { tag, typ, count, val });
            Ok(())
        };

        // TIFF field types: SHORT=3, LONG=4, ASCII=2, DOUBLE=12, LONG8=16
        const TYPE_ASCII: u16 = 2;
        const TYPE_SHORT: u16 = 3;
        const TYPE_LONG: u16 = 4;
        const TYPE_DOUBLE: u16 = 12;
        const TYPE_LONG8: u16 = 16;

        // 256 ImageWidth
        add_entry(&mut bw, &mut self.cursor, 256, TYPE_LONG, 1, &(self.width as u32).to_le_bytes())
            .map_err(|e| format!("TIFF tag: {e}"))?;
        // 257 ImageLength
        add_entry(&mut bw, &mut self.cursor, 257, TYPE_LONG, 1, &(self.height as u32).to_le_bytes())
            .map_err(|e| format!("TIFF tag: {e}"))?;
        // 258 BitsPerSample
        let mut bps = Vec::with_capacity(self.spp * 2);
        for _ in 0..self.spp {
            bps.extend_from_slice(&8u16.to_le_bytes());
        }
        add_entry(&mut bw, &mut self.cursor, 258, TYPE_SHORT, self.spp as u64, &bps)
            .map_err(|e| format!("TIFF tag: {e}"))?;
        // 259 Compression
        add_entry(&mut bw, &mut self.cursor, 259, TYPE_SHORT, 1, &self.compression.tag_value().to_le_bytes())
            .map_err(|e| format!("TIFF tag: {e}"))?;
        // 262 PhotometricInterpretation = RGB (2)
        add_entry(&mut bw, &mut self.cursor, 262, TYPE_SHORT, 1, &2u16.to_le_bytes())
            .map_err(|e| format!("TIFF tag: {e}"))?;
        // 277 SamplesPerPixel
        add_entry(&mut bw, &mut self.cursor, 277, TYPE_SHORT, 1, &(self.spp as u16).to_le_bytes())
            .map_err(|e| format!("TIFF tag: {e}"))?;
        // 284 PlanarConfiguration = Chunky (1)
        add_entry(&mut bw, &mut self.cursor, 284, TYPE_SHORT, 1, &1u16.to_le_bytes())
            .map_err(|e| format!("TIFF tag: {e}"))?;
        // 317 Predictor = 2 (Horizontal differencing) if compressed
        if self.compression != TiffCompression::None {
            add_entry(&mut bw, &mut self.cursor, 317, TYPE_SHORT, 1, &2u16.to_le_bytes())
                .map_err(|e| format!("TIFF tag: {e}"))?;
        }
        // 322 TileWidth, 323 TileLength
        add_entry(&mut bw, &mut self.cursor, 322, TYPE_LONG, 1, &(TIFF_TILE as u32).to_le_bytes())
            .map_err(|e| format!("TIFF tag: {e}"))?;
        add_entry(&mut bw, &mut self.cursor, 323, TYPE_LONG, 1, &(TIFF_TILE as u32).to_le_bytes())
            .map_err(|e| format!("TIFF tag: {e}"))?;

        // 324 TileOffsets & 325 TileByteCounts
        let ntiles = (self.ntx * self.nty) as u64;
        if bigtiff {
            let mut offs = Vec::with_capacity(self.tile_offsets.len() * 8);
            for &o in &self.tile_offsets {
                offs.extend_from_slice(&o.to_le_bytes());
            }
            let mut cnts = Vec::with_capacity(self.tile_counts.len() * 8);
            for &c in &self.tile_counts {
                cnts.extend_from_slice(&c.to_le_bytes());
            }
            add_entry(&mut bw, &mut self.cursor, 324, TYPE_LONG8, ntiles, &offs)
                .map_err(|e| format!("TIFF tag: {e}"))?;
            add_entry(&mut bw, &mut self.cursor, 325, TYPE_LONG8, ntiles, &cnts)
                .map_err(|e| format!("TIFF tag: {e}"))?;
        } else {
            let mut offs = Vec::with_capacity(self.tile_offsets.len() * 4);
            for &o in &self.tile_offsets {
                offs.extend_from_slice(&(o as u32).to_le_bytes());
            }
            let mut cnts = Vec::with_capacity(self.tile_counts.len() * 4);
            for &c in &self.tile_counts {
                cnts.extend_from_slice(&(c as u32).to_le_bytes());
            }
            add_entry(&mut bw, &mut self.cursor, 324, TYPE_LONG, ntiles, &offs)
                .map_err(|e| format!("TIFF tag: {e}"))?;
            add_entry(&mut bw, &mut self.cursor, 325, TYPE_LONG, ntiles, &cnts)
                .map_err(|e| format!("TIFF tag: {e}"))?;
        }

        // 338 ExtraSamples = EXTRASAMPLE_UNASSALPHA (2) when RGBA
        if self.spp == 4 {
            add_entry(&mut bw, &mut self.cursor, 338, TYPE_SHORT, 1, &2u16.to_le_bytes())
                .map_err(|e| format!("TIFF tag: {e}"))?;
        }

        // 33550 ModelPixelScaleTag: [px, py, 0.0]
        let mut pixscale = [0u8; 24];
        pixscale[0..8].copy_from_slice(&self.px.to_le_bytes());
        pixscale[8..16].copy_from_slice(&self.py.to_le_bytes());
        pixscale[16..24].copy_from_slice(&0.0f64.to_le_bytes());
        add_entry(&mut bw, &mut self.cursor, 33550, TYPE_DOUBLE, 3, &pixscale)
            .map_err(|e| format!("TIFF tag: {e}"))?;

        // 33922 ModelTiepointTag: [0, 0, 0, minx, maxy, 0]
        let mut tiepoints = [0u8; 48];
        tiepoints[24..32].copy_from_slice(&self.minx.to_le_bytes());
        tiepoints[32..40].copy_from_slice(&self.maxy.to_le_bytes());
        add_entry(&mut bw, &mut self.cursor, 33922, TYPE_DOUBLE, 6, &tiepoints)
            .map_err(|e| format!("TIFF tag: {e}"))?;

        // 34735 GeoKeyDirectoryTag (GeoKeys MUST be sorted ascending by KeyID)
        let ascii_params = b"WGS 84 / Pseudo-Mercator|WGS 84|\0";
        let geokeys: [u16; 32] = [
            1, 1, 0, 7, // version 1.1.0, 7 keys
            1024, 0, 1, 1, // GTModelTypeGeoKey = ModelTypeProjected
            1025, 0, 1, 1, // GTRasterTypeGeoKey = RasterPixelIsArea
            1026, 34737, 25, 0, // GTCitationGeoKey = "WGS 84 / Pseudo-Mercator|"
            2049, 34737, 7, 25, // GeogCitationGeoKey = "WGS 84|"
            2052, 0, 1, 9001, // GeogLinearUnitsGeoKey = Linear_Meter
            2054, 0, 1, 9102, // GeogAngularUnitsGeoKey = Angular_Degree
            3072, 0, 1, 3857, // ProjectedCSTypeGeoKey = EPSG:3857
        ];
        let mut gk_bytes = Vec::with_capacity(geokeys.len() * 2);
        for &v in &geokeys {
            gk_bytes.extend_from_slice(&v.to_le_bytes());
        }
        add_entry(&mut bw, &mut self.cursor, 34735, TYPE_SHORT, geokeys.len() as u64, &gk_bytes)
            .map_err(|e| format!("TIFF tag: {e}"))?;

        // 34737 GeoAsciiParamsTag
        add_entry(&mut bw, &mut self.cursor, 34737, TYPE_ASCII, ascii_params.len() as u64, ascii_params)
            .map_err(|e| format!("TIFF tag: {e}"))?;

        // Ensure IFD starts on even (or 8-byte) boundary
        let ifd_pad = ((8 - (self.cursor & 7)) & 7) as usize;
        if ifd_pad > 0 {
            bw.write_all(&[0u8; 8][..ifd_pad]).map_err(|e| format!("TIFF pad: {e}"))?;
            self.cursor += ifd_pad as u64;
        }
        let ifd_offset = self.cursor;

        // Sort entries strictly ascending by tag ID (already sorted, defensive)
        entries.sort_by_key(|e| e.tag);

        if bigtiff {
            bw.write_all(&(entries.len() as u64).to_le_bytes())
                .map_err(|e| format!("TIFF IFD: {e}"))?;
            for e in &entries {
                bw.write_all(&e.tag.to_le_bytes()).map_err(|e| format!("TIFF IFD: {e}"))?;
                bw.write_all(&e.typ.to_le_bytes()).map_err(|e| format!("TIFF IFD: {e}"))?;
                bw.write_all(&e.count.to_le_bytes()).map_err(|e| format!("TIFF IFD: {e}"))?;
                bw.write_all(&e.val).map_err(|e| format!("TIFF IFD: {e}"))?;
            }
            bw.write_all(&0u64.to_le_bytes()).map_err(|e| format!("TIFF IFD: {e}"))?;
        } else {
            bw.write_all(&(entries.len() as u16).to_le_bytes())
                .map_err(|e| format!("TIFF IFD: {e}"))?;
            for e in &entries {
                bw.write_all(&e.tag.to_le_bytes()).map_err(|e| format!("TIFF IFD: {e}"))?;
                bw.write_all(&e.typ.to_le_bytes()).map_err(|e| format!("TIFF IFD: {e}"))?;
                bw.write_all(&(e.count as u32).to_le_bytes()).map_err(|e| format!("TIFF IFD: {e}"))?;
                bw.write_all(&e.val[..4]).map_err(|e| format!("TIFF IFD: {e}"))?;
            }
            bw.write_all(&0u32.to_le_bytes()).map_err(|e| format!("TIFF IFD: {e}"))?;
        }

        let mut file = bw.into_inner().map_err(|e| format!("TIFF flush: {e}"))?;
        if bigtiff {
            file.seek(SeekFrom::Start(8)).map_err(|e| format!("TIFF seek: {e}"))?;
            file.write_all(&ifd_offset.to_le_bytes()).map_err(|e| format!("TIFF patch: {e}"))?;
        } else {
            file.seek(SeekFrom::Start(4)).map_err(|e| format!("TIFF seek: {e}"))?;
            file.write_all(&(ifd_offset as u32).to_le_bytes()).map_err(|e| format!("TIFF patch: {e}"))?;
        }
        file.flush().map_err(|e| format!("TIFF flush: {e}"))?;
        Ok(())
    }

    /// Rare-case lossless upgrade: band 0 was opaque (RGB), later band has transparency -> RGBA
    pub fn upgrade_to_rgba(&mut self, pool: &rayon::ThreadPool) -> Result<(), String> {
        let prev_bands = self.bands_written;
        let old_offsets = self.tile_offsets.clone();
        let old_counts = self.tile_counts.clone();
        let outfile = self.outfile.clone();
        let compression = self.compression;
        let ntx = self.ntx;

        // Flush and close current partial RGB file
        if let Some(mut bw) = self.file.take() {
            bw.flush().map_err(|e| format!("TIFF flush: {e}"))?;
        }

        let tmp = PathBuf::from(format!("{}.{}.rgb.tmp", outfile.display(), std::process::id()));
        fs::rename(&outfile, &tmp).map_err(|e| format!("TIFF rename: {e}"))?;

        let mut new_writer = Self::start(
            &outfile,
            self.width,
            self.height,
            4,
            self.compression,
            self.level,
            self.px,
            self.py,
            self.minx,
            self.maxy,
        )?;

        let upgrade_res = (|| -> Result<(), String> {
            let mut old_f = File::open(&tmp).map_err(|e| format!("open tmp tiff: {e}"))?;
            let mut band_rgba = vec![0u8; self.width * TIFF_TILE * 4];
            for bi in 0..prev_bands {
                let y_start = bi * TIFF_TILE;
                let rows = (self.height - y_start).min(TIFF_TILE);
                band_rgba[..self.width * rows * 4].fill(0);
                for tx in 0..ntx {
                    let tid = bi * ntx + tx;
                    let off = old_offsets[tid];
                    let cnt = old_counts[tid] as usize;
                    let mut comp = vec![0u8; cnt];
                    old_f.seek(SeekFrom::Start(off)).map_err(|e| format!("seek tmp tiff: {e}"))?;
                    old_f.read_exact(&mut comp).map_err(|e| format!("read tmp tiff: {e}"))?;
                    let rgb = decompress_rgb_tile(&comp, compression)?;
                    let tx_px = tx * TIFF_TILE;
                    let cols = (self.width - tx_px).min(TIFF_TILE);
                    for r in 0..rows {
                        let s = &rgb[r * TIFF_TILE * 3..r * TIFF_TILE * 3 + cols * 3];
                        let d_off = (r * self.width + tx_px) * 4;
                        let d = &mut band_rgba[d_off..d_off + cols * 4];
                        for (sp, dp) in s.chunks_exact(3).zip(d.chunks_exact_mut(4)) {
                            dp[0] = sp[0];
                            dp[1] = sp[1];
                            dp[2] = sp[2];
                            dp[3] = 255;
                        }
                    }
                }
                new_writer.write_band(pool, &band_rgba, bi, rows)?;
            }
            Ok(())
        })();

        let _ = fs::remove_file(&tmp);
        upgrade_res?;
        *self = new_writer;
        Ok(())
    }
}
