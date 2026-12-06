use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

pub const BAND_HEIGHT: usize = 256;

const ALPHA_RECIP: [u32; 256] = {
    let mut tbl = [0u32; 256];
    let mut a = 1u32;
    while a <= 255 {
        tbl[a as usize] = ((1u32 << 24) + a - 1) / a;
        a += 1;
    }
    tbl
};

#[inline(always)]
pub fn div255(x: u32) -> u32 {
    let x = x + 128;
    (x + (x >> 8)) >> 8
}

/// Output band covering up to `BAND_HEIGHT` rows of RGBA pixels.
/// Uses `Box<[UnsafeCell<u8>]>` so workers obtain element pointers without
/// creating aliasing `&mut` references to a container header.
pub struct Band {
    buf: Box<[UnsafeCell<u8>]>,
    width: usize,
    pub index: AtomicI32,
    pub y_start: AtomicI32,
    pub rows: AtomicI32,
    pub remaining: AtomicI32,
    pub has_alpha: AtomicBool,
    pub multi_layer_touched: AtomicBool,
}

// Safety: Disjoint pixel ranges are written concurrently only while `remaining > 0`,
// and full-band reads/resets occur exclusively when no workers access this band.
unsafe impl Sync for Band {}

impl Band {
    pub fn new(width: usize) -> Self {
        let len = width * BAND_HEIGHT * 4;
        let mut v = Vec::with_capacity(len);
        v.resize_with(len, || UnsafeCell::new(0u8));
        Self {
            buf: v.into_boxed_slice(),
            width,
            index: AtomicI32::new(-1),
            y_start: AtomicI32::new(0),
            rows: AtomicI32::new(0),
            remaining: AtomicI32::new(0),
            has_alpha: AtomicBool::new(false),
            multi_layer_touched: AtomicBool::new(false),
        }
    }

    /// Safety: Caller must have exclusive access (no concurrent worker reads/writes).
    pub unsafe fn prepare(&self, band_idx: usize, height: usize, expected_tiles: i32) {
        let y_start = band_idx * BAND_HEIGHT;
        let rows = (height - y_start).min(BAND_HEIGHT);
        let byte_len = self.width * rows * 4;
        let ptr = self.buf.as_ptr() as *mut u8;
        unsafe {
            std::ptr::write_bytes(ptr, 0, byte_len);
        }
        self.index.store(band_idx as i32, Ordering::Relaxed);
        self.y_start.store(y_start as i32, Ordering::Relaxed);
        self.rows.store(rows as i32, Ordering::Relaxed);
        self.has_alpha.store(false, Ordering::Relaxed);
        self.multi_layer_touched.store(false, Ordering::Relaxed);
        self.remaining.store(expected_tiles, Ordering::Release);
    }

    #[inline]
    fn base_ptr(&self) -> *mut u8 {
        self.buf.as_ptr() as *mut u8
    }

    /// Safety: Caller must ensure all writers to this band have completed (`remaining == 0`).
    #[inline]
    pub unsafe fn as_slice(&self) -> &[u8] {
        let rows = self.rows.load(Ordering::Relaxed) as usize;
        let len = self.width * rows * 4;
        debug_assert!(len <= self.buf.len());
        unsafe { std::slice::from_raw_parts(self.buf.as_ptr() as *const u8, len) }
    }

    /// Safety: Caller must ensure all writers to this band have completed (`remaining == 0`).
    pub unsafe fn check_has_alpha(&self) -> bool {
        if !self.has_alpha.load(Ordering::Relaxed) {
            return false;
        }
        if self.multi_layer_touched.load(Ordering::Relaxed) {
            let data = unsafe { self.as_slice() };
            for px in data.chunks_exact(4) {
                if px[3] != 255 {
                    return true;
                }
            }
            return false;
        }
        true
    }
}

/// Composite an RGBA tile into the overlapping band(s) in the sliding window.
///
/// Safety:
/// - All overlapping bands `b0..=b1` must currently be live in `bands` with matching indices.
/// - No other thread may concurrently write to the pixel rectangle `[xoff, xoff+ts) x [yoff, yoff+ts)`.
#[allow(clippy::too_many_arguments)]
pub unsafe fn composite_into_bands(
    bands: &[Band],
    width: usize,
    height: usize,
    tilesize: usize,
    tile: &[u8],
    xoff: isize,
    yoff: isize,
    layer: usize,
    tile_has_alpha: bool,
    track_opacity: bool,
) {
    let ts = tilesize as isize;
    let w = width as isize;
    let h = height as isize;

    let x0 = if xoff < 0 { -xoff } else { 0 };
    let x1 = if w - xoff < ts { w - xoff } else { ts };
    let y0_all = if yoff < 0 { -yoff } else { 0 };
    let y1_all = if h - yoff < ts { h - yoff } else { ts };
    if x0 >= x1 || y0_all >= y1_all {
        return;
    }

    let out_y0 = (y0_all + yoff) as usize;
    let out_y1 = (y1_all + yoff) as usize;
    let b0 = out_y0 / BAND_HEIGHT;
    let b1 = (out_y1 - 1) / BAND_HEIGHT;
    let ncols = (x1 - x0) as usize;
    let copy_bytes = ncols * 4;
    let dst_x_start = (x0 + xoff) as usize;
    let src_x_start = x0 as usize;
    let window_size = bands.len();

    for bi in b0..=b1 {
        let band = &bands[bi % window_size];
        debug_assert_eq!(band.index.load(Ordering::Relaxed), bi as i32);
        let by_start = band.y_start.load(Ordering::Relaxed) as usize;
        let by_end = by_start + band.rows.load(Ordering::Relaxed) as usize;
        let seg_y0 = out_y0.max(by_start);
        let seg_y1 = out_y1.min(by_end);
        let dst_base = band.base_ptr();

        // Direct row copy for layer 0 OR any opaque overlay layer
        if layer == 0 || !tile_has_alpha {
            let mut found_alpha = false;
            if layer > 0 && track_opacity && band.has_alpha.load(Ordering::Relaxed) {
                band.multi_layer_touched.store(true, Ordering::Relaxed);
            }
            for oy in seg_y0..seg_y1 {
                let sy = (oy as isize - yoff) as usize;
                let s_off = (sy * tilesize + src_x_start) * 4;
                let src_slice = &tile[s_off..s_off + copy_bytes];
                let d_off = ((oy - by_start) * width + dst_x_start) * 4;
                unsafe {
                    std::ptr::copy_nonoverlapping(src_slice.as_ptr(), dst_base.add(d_off), copy_bytes);
                }
                if layer == 0 && track_opacity && tile_has_alpha && !found_alpha {
                    for px in src_slice.chunks_exact(4) {
                        if px[3] != 255 {
                            found_alpha = true;
                            break;
                        }
                    }
                }
            }
            if found_alpha {
                band.has_alpha.store(true, Ordering::Relaxed);
            }
        } else {
            if track_opacity && band.has_alpha.load(Ordering::Relaxed) {
                band.multi_layer_touched.store(true, Ordering::Relaxed);
            }
            for oy in seg_y0..seg_y1 {
                let sy = (oy as isize - yoff) as usize;
                let s_off = (sy * tilesize + src_x_start) * 4;
                let src_slice = &tile[s_off..s_off + copy_bytes];
                let d_off = ((oy - by_start) * width + dst_x_start) * 4;
                let dst_slice =
                    unsafe { std::slice::from_raw_parts_mut(dst_base.add(d_off), copy_bytes) };

                for (s, d) in src_slice.chunks_exact(4).zip(dst_slice.chunks_exact_mut(4)) {
                    let an = s[3] as u32;
                    if an == 0 {
                        continue;
                    }
                    let ae = d[3] as u32;
                    if an == 255 || ae == 0 {
                        d.copy_from_slice(s);
                        continue;
                    }
                    if ae == 255 {
                        let inv = 255 - an;
                        d[0] = div255(s[0] as u32 * an + d[0] as u32 * inv) as u8;
                        d[1] = div255(s[1] as u32 * an + d[1] as u32 * inv) as u8;
                        d[2] = div255(s[2] as u32 * an + d[2] as u32 * inv) as u8;
                        d[3] = 255;
                        continue;
                    }
                    let we = div255(ae * (255 - an));
                    let ao = an + we;
                    let r = ALPHA_RECIP[ao as usize] as u64;
                    let half = ao >> 1;
                    d[0] = (((s[0] as u32 * an + d[0] as u32 * we + half) as u64 * r) >> 24) as u8;
                    d[1] = (((s[1] as u32 * an + d[1] as u32 * we + half) as u64 * r) >> 24) as u8;
                    d[2] = (((s[2] as u32 * an + d[2] as u32 * we + half) as u64 * r) >> 24) as u8;
                    d[3] = ao as u8;
                }
            }
        }
    }
}
