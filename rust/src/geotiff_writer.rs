use std::cell::RefCell;
use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use flate2::{Compress, Compression, FlushCompress, Status};
use rayon::prelude::*;

use crate::composite::BAND_HEIGHT;

pub const TIFF_TILE: usize = 256;
const _: () = assert!(BAND_HEIGHT == TIFF_TILE);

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

/// Fast hash-table TIFF 6.0 LZW encoder (MSB-first, early-change, libtiff LZWPostEncode-compatible).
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

        // Match libtiff LZWPostEncode: account for the decoder's pending table entry
        // before choosing the bit width for EOI.
        next_code += 1;
        match next_code {
            512 => bits = 10,
            1024 => bits = 11,
            2048 => bits = 12,
            4094 => {
                emit(&mut out, &mut bitbuf, &mut nbits, 256, 12);
                bits = 9;
            }
            _ => {}
        }

        emit(&mut out, &mut bitbuf, &mut nbits, 257, bits); // EOI
        if nbits > 0 {
            out.push((bitbuf << (8 - nbits)) as u8);
        }
        out
    }
}

struct TileScratch {
    raw: Vec<u8>,
    lzw: Option<LzwEncoder>,
    zlib: Option<(u32, Compress)>,
    zstd: Option<(i32, zstd::bulk::Compressor<'static>)>,
}

thread_local! {
    static TILE_SCRATCH: RefCell<TileScratch> = const {
        RefCell::new(TileScratch {
            raw: Vec::new(),
            lzw: None,
            zlib: None,
            zstd: None,
        })
    };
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

    TILE_SCRATCH.with(|cell| {
        let mut sc = cell.borrow_mut();
        let TileScratch {
            raw: raw_buf,
            lzw: lzw_slot,
            zlib: zlib_slot,
            zstd: zstd_slot,
        } = &mut *sc;
        if raw_buf.len() < tilebytes {
            raw_buf.resize(tilebytes, 0);
        }
        let raw = &mut raw_buf[..tilebytes];
        if cols < TIFF_TILE || nrows < TIFF_TILE {
            raw.fill(0);
        }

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
            return Ok(raw.to_vec());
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
                let lzw = lzw_slot.get_or_insert_with(LzwEncoder::new);
                Ok(lzw.compress(raw))
            }
            TiffCompression::Deflate => {
                let lvl = level.unwrap_or(6) as u32;
                let comp = match zlib_slot.as_mut() {
                    Some((l, c)) if *l == lvl => {
                        c.reset();
                        c
                    }
                    _ => {
                        *zlib_slot = Some((lvl, Compress::new(Compression::new(lvl), true)));
                        &mut zlib_slot.as_mut().unwrap().1
                    }
                };
                let mut out = vec![0u8; tilebytes / 2 + 1024];
                let mut out_pos = 0usize;
                loop {
                    if out_pos == out.len() {
                        out.resize(out.len() * 2, 0);
                    }
                    let in_pos = comp.total_in() as usize;
                    let before = comp.total_out();
                    let status = comp
                        .compress(&raw[in_pos..], &mut out[out_pos..], FlushCompress::Finish)
                        .map_err(|e| format!("TIFF deflate error: {e}"))?;
                    out_pos += (comp.total_out() - before) as usize;
                    if matches!(status, Status::StreamEnd) {
                        break;
                    }
                }
                out.truncate(out_pos);
                Ok(out)
            }
            TiffCompression::Zstd => {
                let lvl = level.unwrap_or(9);
                let zc = match zstd_slot.as_mut() {
                    Some((l, c)) if *l == lvl => c,
                    _ => {
                        let c = zstd::bulk::Compressor::new(lvl)
                            .map_err(|e| format!("TIFF zstd init error: {e}"))?;
                        *zstd_slot = Some((lvl, c));
                        &mut zstd_slot.as_mut().unwrap().1
                    }
                };
                zc.compress(raw)
                    .map_err(|e| format!("TIFF zstd error: {e}"))
            }
        }
    })
}

#[derive(Clone, Copy)]
struct IfdEntry {
    tag: u16,
    typ: u16,
    count: u64,
    val: [u8; 8],
}

pub struct GeoTiffWriter {
    file: Option<BufWriter<File>>,
    width: usize,
    height: usize,
    spp: usize,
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
        let ntx = width.div_ceil(TIFF_TILE);
        let nty = height.div_ceil(TIFF_TILE);
        let total_tiles = ntx * nty;

        // Conservative on-disk upper bound including tile padding, worst-case codec expansion, and IFD metadata
        let tile_bytes = (TIFF_TILE * TIFF_TILE * spp) as u64;
        let worst_tile_data = (total_tiles as u64)
            .saturating_mul(tile_bytes)
            .saturating_mul(3)
            / 2;
        let worst_total = worst_tile_data
            .saturating_add((total_tiles as u64).saturating_mul(16))
            .saturating_add(64 * 1024);
        let bigtiff = worst_total >= u32::MAX as u64;

        let f = File::create(outfile)
            .map_err(|e| format!("TIF failure (open {}): {e}", outfile.display()))?;
        let mut bw = BufWriter::with_capacity(256 * 1024, f);

        let cursor: u64 = if bigtiff {
            let mut hdr = [0u8; 16];
            hdr[0] = b'I';
            hdr[1] = b'I';
            hdr[2..4].copy_from_slice(&43u16.to_le_bytes());
            hdr[4..6].copy_from_slice(&8u16.to_le_bytes());
            bw.write_all(&hdr)
                .map_err(|e| format!("TIFF header write: {e}"))?;
            16
        } else {
            let mut hdr = [0u8; 8];
            hdr[0] = b'I';
            hdr[1] = b'I';
            hdr[2..4].copy_from_slice(&42u16.to_le_bytes());
            bw.write_all(&hdr)
                .map_err(|e| format!("TIFF header write: {e}"))?;
            8
        };

        Ok(Self {
            file: Some(bw),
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
            bw.write_all(&comp)
                .map_err(|e| format!("TIFF tile write: {e}"))?;
            self.cursor += comp.len() as u64;
        }
        Ok(())
    }

    pub fn finish(&mut self) -> Result<(), String> {
        let Some(mut bw) = self.file.take() else {
            return Ok(());
        };
        self.write_ifd(&mut bw)
            .map_err(|e| format!("TIFF finalize error: {e}"))
    }

    fn write_ifd(&mut self, bw: &mut BufWriter<File>) -> io::Result<()> {
        let pad = ((8 - (self.cursor & 7)) & 7) as usize;
        if pad > 0 {
            bw.write_all(&[0u8; 8][..pad])?;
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
                    let off32 = u32::try_from(off).map_err(|_| {
                        io::Error::other("Classic TIFF offset overflow (> 4 GiB)")
                    })?;
                    val[..4].copy_from_slice(&off32.to_le_bytes());
                }
            }
            entries.push(IfdEntry { tag, typ, count, val });
            Ok(())
        };

        const TYPE_ASCII: u16 = 2;
        const TYPE_SHORT: u16 = 3;
        const TYPE_LONG: u16 = 4;
        const TYPE_DOUBLE: u16 = 12;
        const TYPE_LONG8: u16 = 16;

        add_entry(bw, &mut self.cursor, 256, TYPE_LONG, 1, &(self.width as u32).to_le_bytes())?;
        add_entry(bw, &mut self.cursor, 257, TYPE_LONG, 1, &(self.height as u32).to_le_bytes())?;

        let mut bps = Vec::with_capacity(self.spp * 2);
        for _ in 0..self.spp {
            bps.extend_from_slice(&8u16.to_le_bytes());
        }
        add_entry(bw, &mut self.cursor, 258, TYPE_SHORT, self.spp as u64, &bps)?;
        add_entry(bw, &mut self.cursor, 259, TYPE_SHORT, 1, &self.compression.tag_value().to_le_bytes())?;
        add_entry(bw, &mut self.cursor, 262, TYPE_SHORT, 1, &2u16.to_le_bytes())?;
        add_entry(bw, &mut self.cursor, 277, TYPE_SHORT, 1, &(self.spp as u16).to_le_bytes())?;
        add_entry(bw, &mut self.cursor, 284, TYPE_SHORT, 1, &1u16.to_le_bytes())?;

        if self.compression != TiffCompression::None {
            add_entry(bw, &mut self.cursor, 317, TYPE_SHORT, 1, &2u16.to_le_bytes())?;
        }

        add_entry(bw, &mut self.cursor, 322, TYPE_LONG, 1, &(TIFF_TILE as u32).to_le_bytes())?;
        add_entry(bw, &mut self.cursor, 323, TYPE_LONG, 1, &(TIFF_TILE as u32).to_le_bytes())?;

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
            add_entry(bw, &mut self.cursor, 324, TYPE_LONG8, ntiles, &offs)?;
            add_entry(bw, &mut self.cursor, 325, TYPE_LONG8, ntiles, &cnts)?;
        } else {
            let mut offs = Vec::with_capacity(self.tile_offsets.len() * 4);
            for &o in &self.tile_offsets {
                let o32 = u32::try_from(o)
                    .map_err(|_| io::Error::other("Classic TIFF tile offset overflow (> 4 GiB)"))?;
                offs.extend_from_slice(&o32.to_le_bytes());
            }
            let mut cnts = Vec::with_capacity(self.tile_counts.len() * 4);
            for &c in &self.tile_counts {
                let c32 = u32::try_from(c)
                    .map_err(|_| io::Error::other("Classic TIFF tile count overflow (> 4 GiB)"))?;
                cnts.extend_from_slice(&c32.to_le_bytes());
            }
            add_entry(bw, &mut self.cursor, 324, TYPE_LONG, ntiles, &offs)?;
            add_entry(bw, &mut self.cursor, 325, TYPE_LONG, ntiles, &cnts)?;
        }

        if self.spp == 4 {
            add_entry(bw, &mut self.cursor, 338, TYPE_SHORT, 1, &2u16.to_le_bytes())?;
        }

        let mut pixscale = [0u8; 24];
        pixscale[0..8].copy_from_slice(&self.px.to_le_bytes());
        pixscale[8..16].copy_from_slice(&self.py.to_le_bytes());
        add_entry(bw, &mut self.cursor, 33550, TYPE_DOUBLE, 3, &pixscale)?;

        let mut tiepoints = [0u8; 48];
        tiepoints[24..32].copy_from_slice(&self.minx.to_le_bytes());
        tiepoints[32..40].copy_from_slice(&self.maxy.to_le_bytes());
        add_entry(bw, &mut self.cursor, 33922, TYPE_DOUBLE, 6, &tiepoints)?;

        let ascii_params = b"WGS 84 / Pseudo-Mercator|WGS 84|\0";
        let geokeys: [u16; 32] = [
            1, 1, 0, 7,
            1024, 0, 1, 1,
            1025, 0, 1, 1,
            1026, 34737, 25, 0,
            2049, 34737, 7, 25,
            2052, 0, 1, 9001,
            2054, 0, 1, 9102,
            3072, 0, 1, 3857,
        ];
        let mut gk_bytes = Vec::with_capacity(geokeys.len() * 2);
        for &v in &geokeys {
            gk_bytes.extend_from_slice(&v.to_le_bytes());
        }
        add_entry(bw, &mut self.cursor, 34735, TYPE_SHORT, geokeys.len() as u64, &gk_bytes)?;
        add_entry(bw, &mut self.cursor, 34737, TYPE_ASCII, ascii_params.len() as u64, ascii_params)?;

        let ifd_pad = ((8 - (self.cursor & 7)) & 7) as usize;
        if ifd_pad > 0 {
            bw.write_all(&[0u8; 8][..ifd_pad])?;
            self.cursor += ifd_pad as u64;
        }
        let ifd_offset = self.cursor;

        if bigtiff {
            bw.write_all(&(entries.len() as u64).to_le_bytes())?;
            for e in &entries {
                bw.write_all(&e.tag.to_le_bytes())?;
                bw.write_all(&e.typ.to_le_bytes())?;
                bw.write_all(&e.count.to_le_bytes())?;
                bw.write_all(&e.val)?;
            }
            bw.write_all(&0u64.to_le_bytes())?;
        } else {
            let ifd32 = u32::try_from(ifd_offset)
                .map_err(|_| io::Error::other("Classic TIFF IFD offset overflow (> 4 GiB)"))?;
            bw.write_all(&(entries.len() as u16).to_le_bytes())?;
            for e in &entries {
                bw.write_all(&e.tag.to_le_bytes())?;
                bw.write_all(&e.typ.to_le_bytes())?;
                bw.write_all(&(e.count as u32).to_le_bytes())?;
                bw.write_all(&e.val[..4])?;
            }
            bw.write_all(&0u32.to_le_bytes())?;
            bw.flush()?;
            let file = bw.get_mut();
            file.seek(SeekFrom::Start(4))?;
            file.write_all(&ifd32.to_le_bytes())?;
            file.flush()?;
            return Ok(());
        }

        bw.flush()?;
        let file = bw.get_mut();
        file.seek(SeekFrom::Start(8))?;
        file.write_all(&ifd_offset.to_le_bytes())?;
        file.flush()?;
        Ok(())
    }
}
