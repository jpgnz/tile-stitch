use std::fs::{self, File};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use flate2::{Compress, Compression, FlushCompress, Status};
use rayon::prelude::*;

use crate::composite::BAND_HEIGHT;

pub struct PngStripChunk {
    pub idat_frame: Vec<u8>,
    pub adler: u32,
    pub uncomp_len: usize,
}

enum PngSink {
    File(BufWriter<File>),
    Stdout(BufWriter<io::Stdout>),
}

impl Write for PngSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            PngSink::File(w) => w.write(buf),
            PngSink::Stdout(w) => w.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            PngSink::File(w) => w.flush(),
            PngSink::Stdout(w) => w.flush(),
        }
    }
}

pub struct PngWriter {
    sink: Option<PngSink>,
    outfile: Option<PathBuf>,
    width: usize,
    height: usize,
    pub spp: usize,
    level: u32,
    running_adler: u32,
    pub rows_written: usize,
}

#[inline]
pub fn adler32_combine(adler1: u32, adler2: u32, len2: usize) -> u32 {
    const BASE: u64 = 65521;
    let rem = (len2 as u64) % BASE;
    let mut sum1 = (adler1 & 0xFFFF) as u64;
    let mut sum2 = (rem * sum1) % BASE;
    sum1 += (adler2 & 0xFFFF) as u64 + BASE - 1;
    sum2 += ((adler1 >> 16) & 0xFFFF) as u64 + ((adler2 >> 16) & 0xFFFF) as u64 + BASE - rem;
    if sum1 >= BASE {
        sum1 -= BASE;
    }
    if sum1 >= BASE {
        sum1 -= BASE;
    }
    if sum2 >= (BASE << 1) {
        sum2 -= BASE << 1;
    }
    if sum2 >= BASE {
        sum2 -= BASE;
    }
    (sum1 | (sum2 << 16)) as u32
}

fn write_raw_chunk<W: Write>(w: &mut W, ctype: &[u8; 4], data: &[u8]) -> io::Result<()> {
    let mut hdr = [0u8; 8];
    hdr[..4].copy_from_slice(&(data.len() as u32).to_be_bytes());
    hdr[4..8].copy_from_slice(ctype);
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(ctype);
    hasher.update(data);
    let crc = hasher.finalize().to_be_bytes();

    w.write_all(&hdr)?;
    if !data.is_empty() {
        w.write_all(data)?;
    }
    w.write_all(&crc)?;
    Ok(())
}

fn filter_strip(rgba: &[u8], width: usize, nrows: usize, spp: usize, use_sub: bool) -> Vec<u8> {
    let raw_row = width * spp;
    let filt_row = raw_row + 1;
    let ftype: u8 = if use_sub { 1 } else { 0 };
    let mut out = vec![0u8; nrows * filt_row];

    for r in 0..nrows {
        let src = &rgba[r * width * 4..(r + 1) * width * 4];
        let dst = &mut out[r * filt_row..(r + 1) * filt_row];
        dst[0] = ftype;
        let p = &mut dst[1..];

        if !use_sub {
            if spp == 4 {
                p.copy_from_slice(src);
            } else {
                for (s, d) in src.chunks_exact(4).zip(p.chunks_exact_mut(3)) {
                    d[0] = s[0];
                    d[1] = s[1];
                    d[2] = s[2];
                }
            }
        } else if spp == 4 {
            p[..4].copy_from_slice(&src[..4]);
            for x in 1..width {
                let c = x * 4;
                p[c] = src[c].wrapping_sub(src[c - 4]);
                p[c + 1] = src[c + 1].wrapping_sub(src[c - 3]);
                p[c + 2] = src[c + 2].wrapping_sub(src[c - 2]);
                p[c + 3] = src[c + 3].wrapping_sub(src[c - 1]);
            }
        } else {
            p[0] = src[0];
            p[1] = src[1];
            p[2] = src[2];
            for x in 1..width {
                let sc = x * 4;
                let dc = x * 3;
                p[dc] = src[sc].wrapping_sub(src[sc - 4]);
                p[dc + 1] = src[sc + 1].wrapping_sub(src[sc - 3]);
                p[dc + 2] = src[sc + 2].wrapping_sub(src[sc - 2]);
            }
        }
    }

    out
}

fn compress_strip(filtered: &[u8], level: u32) -> PngStripChunk {
    let uncomp_len = filtered.len();
    let adler = simd_adler32::adler32(&filtered);

    if level == 0 {
        let nblocks = uncomp_len.div_ceil(65535).max(1);
        let payload_len = uncomp_len + nblocks * 5;
        let mut frame = Vec::with_capacity(payload_len + 12);
        frame.extend_from_slice(&(payload_len as u32).to_be_bytes());
        frame.extend_from_slice(b"IDAT");

        let mut pos = 0;
        while pos < uncomp_len {
            let chunk = (uncomp_len - pos).min(65535);
            let len16 = chunk as u16;
            let nlen16 = !len16;
            frame.push(0x00);
            frame.extend_from_slice(&len16.to_le_bytes());
            frame.extend_from_slice(&nlen16.to_le_bytes());
            frame.extend_from_slice(&filtered[pos..pos + chunk]);
            pos += chunk;
        }
        let crc = crc32fast::hash(&frame[4..]);
        frame.extend_from_slice(&crc.to_be_bytes());
        return PngStripChunk {
            idat_frame: frame,
            adler,
            uncomp_len,
        };
    }

    let mut comp = Compress::new(Compression::new(level), false);
    let mut cap = uncomp_len + (uncomp_len >> 3) + 1024;
    let mut frame = vec![0u8; cap + 12];
    frame[4..8].copy_from_slice(b"IDAT");

    let mut out_pos = 0usize;
    loop {
        if out_pos == cap {
            cap *= 2;
            frame.resize(cap + 12, 0);
        }
        let in_pos = comp.total_in() as usize;
        let before_out = comp.total_out();
        let status = comp
            .compress(
                &filtered[in_pos..],
                &mut frame[8 + out_pos..8 + cap],
                FlushCompress::Sync,
            )
            .expect("zlib-rs compress failed");
        out_pos += (comp.total_out() - before_out) as usize;
        if comp.total_in() as usize == uncomp_len && out_pos < cap && matches!(status, Status::Ok) {
            break;
        }
    }

    frame.truncate(8 + out_pos);
    frame[0..4].copy_from_slice(&(out_pos as u32).to_be_bytes());
    let crc = crc32fast::hash(&frame[4..]);
    frame.extend_from_slice(&crc.to_be_bytes());

    PngStripChunk {
        idat_frame: frame,
        adler,
        uncomp_len,
    }
}

impl PngWriter {
    pub fn start(
        outfile: Option<&Path>,
        width: usize,
        height: usize,
        spp: usize,
        level: u32,
    ) -> Result<Self, String> {
        let mut sink = match outfile {
            Some(p) => {
                let f = File::create(p).map_err(|e| format!("{}: {e}", p.display()))?;
                PngSink::File(BufWriter::with_capacity(256 * 1024, f))
            }
            None => PngSink::Stdout(BufWriter::with_capacity(256 * 1024, io::stdout())),
        };

        sink.write_all(b"\x89PNG\r\n\x1a\n")
            .map_err(|e| format!("PNG write error: {e}"))?;

        let mut ihdr = [0u8; 13];
        ihdr[0..4].copy_from_slice(&(width as u32).to_be_bytes());
        ihdr[4..8].copy_from_slice(&(height as u32).to_be_bytes());
        ihdr[8] = 8;
        ihdr[9] = if spp == 3 { 2 } else { 6 };
        ihdr[10] = 0;
        ihdr[11] = 0;
        ihdr[12] = 0;
        write_raw_chunk(&mut sink, b"IHDR", &ihdr).map_err(|e| format!("PNG write error: {e}"))?;
        write_raw_chunk(&mut sink, b"IDAT", &[0x78, 0x01])
            .map_err(|e| format!("PNG write error: {e}"))?;

        Ok(Self {
            sink: Some(sink),
            outfile: outfile.map(Path::to_path_buf),
            width,
            height,
            spp,
            level,
            running_adler: 1,
            rows_written: 0,
        })
    }

    pub fn write_band(&mut self, pool: &rayon::ThreadPool, band_rgba: &[u8], rows: usize) -> Result<(), String> {
        let mut nparts = pool.current_num_threads().min(rows).max(1);
        while nparts > 1 && rows / nparts < 16 {
            nparts -= 1;
        }

        let base = rows / nparts;
        let rem = rows % nparts;
        let mut ranges = Vec::with_capacity(nparts);
        let mut y = 0;
        for i in 0..nparts {
            let cnt = base + usize::from(i < rem);
            ranges.push((y, cnt));
            y += cnt;
        }

        let width = self.width;
        let spp = self.spp;
        let level = self.level;
        let use_sub = level > 0;

        let chunks: Vec<PngStripChunk> = pool.install(|| {
            ranges
                .into_par_iter()
                .map(|(y0, cnt)| {
                    let slice = &band_rgba[y0 * width * 4..(y0 + cnt) * width * 4];
                    let filtered = filter_strip(slice, width, cnt, spp, use_sub);
                    compress_strip(&filtered, level)
                })
                .collect()
        });

        let sink = self.sink.as_mut().unwrap();
        for ch in chunks {
            sink.write_all(&ch.idat_frame)
                .map_err(|e| format!("PNG write error: {e}"))?;
            self.running_adler = adler32_combine(self.running_adler, ch.adler, ch.uncomp_len);
        }
        self.rows_written += rows;
        Ok(())
    }

    fn finish_inner(&mut self, patch_height: Option<usize>) -> Result<(), String> {
        let Some(mut sink) = self.sink.take() else {
            return Ok(());
        };
        let mut tail = [0u8; 9];
        tail[0] = 0x01;
        tail[1] = 0x00;
        tail[2] = 0x00;
        tail[3] = 0xFF;
        tail[4] = 0xFF;
        tail[5..9].copy_from_slice(&self.running_adler.to_be_bytes());

        write_raw_chunk(&mut sink, b"IDAT", &tail).map_err(|e| format!("PNG write error: {e}"))?;
        write_raw_chunk(&mut sink, b"IEND", &[]).map_err(|e| format!("PNG write error: {e}"))?;
        sink.flush().map_err(|e| format!("PNG flush error: {e}"))?;

        if let (Some(ph), PngSink::File(bw)) = (patch_height, sink) {
            let mut file = bw.into_inner().map_err(|e| format!("PNG flush error: {e}"))?;
            let mut ihdr = [0u8; 17];
            ihdr[0..4].copy_from_slice(b"IHDR");
            ihdr[4..8].copy_from_slice(&(self.width as u32).to_be_bytes());
            ihdr[8..12].copy_from_slice(&(ph as u32).to_be_bytes());
            ihdr[12] = 8;
            ihdr[13] = if self.spp == 3 { 2 } else { 6 };
            ihdr[14] = 0;
            ihdr[15] = 0;
            ihdr[16] = 0;
            let crc = crc32fast::hash(&ihdr);
            let mut patch = [0u8; 13];
            patch[0..4].copy_from_slice(&(ph as u32).to_be_bytes());
            patch[4..9].copy_from_slice(&ihdr[12..17]);
            patch[9..13].copy_from_slice(&crc.to_be_bytes());
            file.seek(SeekFrom::Start(20))
                .map_err(|e| format!("PNG seek error: {e}"))?;
            file.write_all(&patch)
                .map_err(|e| format!("PNG patch error: {e}"))?;
            file.flush().map_err(|e| format!("PNG flush error: {e}"))?;
        }
        Ok(())
    }

    pub fn finish(&mut self) -> Result<(), String> {
        self.finish_inner(None)
    }

    /// Rare-case lossless upgrade: band 0 was opaque (RGB), later band has transparency -> RGBA
    pub fn upgrade_to_rgba(&mut self, pool: &rayon::ThreadPool) -> Result<(), String> {
        let outfile = self
            .outfile
            .clone()
            .ok_or_else(|| "Cannot upgrade non-seekable stdout PNG".to_string())?;
        let prev_rows = self.rows_written;
        self.finish_inner(Some(prev_rows))?;

        let tmp = PathBuf::from(format!("{}.{}.rgb.tmp", outfile.display(), std::process::id()));
        fs::rename(&outfile, &tmp).map_err(|e| format!("rename error: {e}"))?;

        let mut new_writer = Self::start(Some(&outfile), self.width, self.height, 4, self.level)?;

        let read_res = (|| -> Result<(), String> {
            let f = File::open(&tmp).map_err(|e| format!("open tmp png: {e}"))?;
            let dec = png::Decoder::new(io::BufReader::new(f));
            let mut reader = dec.read_info().map_err(|e| format!("read tmp png: {e}"))?;
            let mut band_rgba = vec![0u8; self.width * BAND_HEIGHT * 4];
            let mut y = 0;
            while y < prev_rows {
                let cnt = (prev_rows - y).min(BAND_HEIGHT);
                for r in 0..cnt {
                    let row = reader
                        .next_row()
                        .map_err(|e| format!("read tmp png row: {e}"))?
                        .ok_or_else(|| "unexpected EOF in tmp png".to_string())?;
                    let dst = &mut band_rgba[r * self.width * 4..(r + 1) * self.width * 4];
                    for (s, d) in row.data().chunks_exact(3).zip(dst.chunks_exact_mut(4)) {
                        d[0] = s[0];
                        d[1] = s[1];
                        d[2] = s[2];
                        d[3] = 255;
                    }
                }
                new_writer.write_band(pool, &band_rgba, cnt)?;
                y += cnt;
            }
            Ok(())
        })();

        let _ = fs::remove_file(&tmp);
        read_res?;
        *self = new_writer;
        Ok(())
    }
}
