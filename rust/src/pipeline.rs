use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch, Notify, Semaphore};

use crate::cache::{cache_load, cache_path_for, cache_store, MAX_TILE_BYTES};
use crate::composite::{composite_into_bands, Band, BAND_HEIGHT};
use crate::decode::{decode_tile, DecodedTile};
use crate::geotiff_writer::{GeoTiffWriter, TiffCompression};
use crate::png_writer::PngWriter;
use crate::template::{xorshift64, UrlTemplate};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutFormat {
    Png,
    GeoTiff,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelMode {
    Auto,
    Rgb,
    Rgba,
}

pub struct Config {
    pub width: usize,
    pub height: usize,
    pub tilesize: usize,
    pub zoom: i32,
    pub tx1: u32,
    pub ty1: u32,
    pub ntx: u32,
    pub nty: u32,
    pub xa: isize,
    pub ya: isize,
    pub templates: Vec<UrlTemplate>,
    pub cache_dir: Option<PathBuf>,
    pub outfmt: OutFormat,
    pub outfile: Option<PathBuf>,
    pub compress_level: Option<i32>,
    pub tiff_compression: TiffCompression,
    pub channel_mode: ChannelMode,
    pub px: f64,
    pub py: f64,
    pub minx: f64,
    pub maxy: f64,
    pub parallel: usize,
    pub threads: usize,
    pub retries: u32,
    pub retry_delay: u32,
    pub socks5_hostname: Option<String>,
}

struct Shared {
    cfg: Config,
    nbands: usize,
    window_size: usize,
    bands: Vec<Band>,
    band_mu: Mutex<(usize, usize)>, // (next_write_band, window_tail_band)
    band_ready_cv: Condvar,
    window_tx: watch::Sender<(usize, usize)>,
    done_tiles: AtomicI64,
    total_tiles: i64,
    log_mu: Mutex<Instant>,
    fatal: AtomicBool,
    fatal_msg: Mutex<Option<String>>,
    pending_decode: AtomicUsize,
    decode_avail: Notify,
    final_spp: AtomicUsize,
}

impl Shared {
    fn set_error(&self, msg: String) {
        let mut guard = self.fatal_msg.lock().unwrap();
        if !self.fatal.load(Ordering::Relaxed) {
            *guard = Some(msg);
            self.fatal.store(true, Ordering::Release);
        }
        drop(guard);
        let cur = *self.band_mu.lock().unwrap();
        self.band_ready_cv.notify_all();
        let _ = self.window_tx.send(cur);
        self.decode_avail.notify_waiters();
    }

    fn is_fatal(&self) -> bool {
        self.fatal.load(Ordering::Acquire)
    }

    fn report_progress(&self, url: &str, note: &str) {
        let done = self.done_tiles.fetch_add(1, Ordering::Relaxed) + 1;
        let is_last = done >= self.total_tiles;
        let now = Instant::now();
        let mut last = self.log_mu.lock().unwrap();
        if is_last || now.duration_since(*last) >= Duration::from_millis(100) {
            *last = now;
            eprintln!(
                "{:0.2}%: {}{}",
                100.0 * (done as f64) / (self.total_tiles as f64),
                url,
                note
            );
        }
    }

    fn band_expected_tiles(&self, band_idx: usize) -> i32 {
        let y_start = band_idx * BAND_HEIGHT;
        let y_end = (y_start + BAND_HEIGHT).min(self.cfg.height);
        let ya = self.cfg.ya as usize;
        let ts = self.cfg.tilesize;
        let ty_first_off = (y_start + ya) / ts;
        let ty_last_off = ((y_end - 1 + ya) / ts).min(self.cfg.nty as usize - 1);
        let nrows_tiles = ty_last_off.saturating_sub(ty_first_off) + 1;
        (self.cfg.ntx as usize * nrows_tiles * self.cfg.templates.len()) as i32
    }

    fn tile_band_range(&self, ty: u32) -> Option<(usize, usize)> {
        let yoff = ((ty - self.cfg.ty1) as isize) * (self.cfg.tilesize as isize) - self.cfg.ya;
        let y0 = yoff.max(0) as usize;
        let y1 = (yoff + self.cfg.tilesize as isize).min(self.cfg.height as isize);
        if y1 <= y0 as isize {
            return None;
        }
        let b0 = y0 / BAND_HEIGHT;
        let b1 = ((y1 as usize) - 1) / BAND_HEIGHT;
        Some((b0, b1))
    }

    fn mark_tile_complete(&self, ty: u32, missing_on_layer0: bool) {
        if let Some((b0, b1)) = self.tile_band_range(ty) {
            let mut notify = false;
            for bi in b0..=b1 {
                let band = &self.bands[bi % self.window_size];
                if missing_on_layer0 {
                    band.has_alpha.store(true, Ordering::Relaxed);
                }
                if band.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                    notify = true;
                }
            }
            if notify {
                let _g = self.band_mu.lock().unwrap();
                self.band_ready_cv.notify_one();
            }
        }
    }
}

thread_local! {
    static SCRATCH_TILE: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static WORKER_RNG: RefCell<u64> = RefCell::new(0);
}

fn expand_url_tl(tpl: &UrlTemplate, zoom: i32, tx: u32, ty: u32) -> String {
    WORKER_RNG.with(|cell| {
        let mut r = cell.borrow_mut();
        if *r == 0 {
            let tid = std::thread::current().id();
            let mut h: u64 = 0x9E3779B97F4A7C15 ^ (std::process::id() as u64);
            for b in format!("{tid:?}").bytes() {
                h ^= b as u64;
                h = h.wrapping_mul(1099511628211);
            }
            *r = if h == 0 { 1 } else { h };
        }
        let _ = xorshift64(&mut r);
        tpl.expand(zoom, tx, ty, &mut r)
    })
}

fn decode_and_composite(
    shared: &Shared,
    data: &[u8],
    tx: u32,
    ty: u32,
    layer: usize,
    url: &str,
    cache_store_path: Option<&PathBuf>,
    worker_id: usize,
) {
    if shared.is_fatal() {
        return;
    }

    let ts = shared.cfg.tilesize;
    let need = ts * ts * 4;
    let res = SCRATCH_TILE.with(|cell| {
        let mut buf = cell.borrow_mut();
        if buf.len() < need {
            buf.resize(need, 0);
        }
        let tile = &mut buf[..need];
        match decode_tile(data, ts, tile, url) {
            Ok(DecodedTile::Rgba { has_alpha_chan }) => {
                if let Some(cp) = cache_store_path {
                    cache_store(cp, worker_id, data);
                }
                let xoff = ((tx - shared.cfg.tx1) as isize) * (ts as isize) - shared.cfg.xa;
                let yoff = ((ty - shared.cfg.ty1) as isize) * (ts as isize) - shared.cfg.ya;
                composite_into_bands(
                    &shared.bands,
                    shared.cfg.width,
                    shared.cfg.height,
                    ts,
                    tile,
                    xoff,
                    yoff,
                    layer,
                    has_alpha_chan,
                );
                Ok(false)
            }
            Ok(DecodedTile::Unrecognized) => Ok(true),
            Err(e) => Err(e),
        }
    });

    match res {
        Ok(unrecognized) => {
            shared.mark_tile_complete(ty, unrecognized && layer == 0);
        }
        Err(e) => {
            shared.set_error(e);
        }
    }
}

fn retryable_http_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504)
}

fn retryable_reqwest_error(err: &reqwest::Error) -> bool {
    err.is_timeout() || err.is_connect() || err.is_request() || err.is_body() || err.is_decode()
}

struct HttpJob {
    tx: u32,
    ty: u32,
    layer: usize,
}

async fn fetch_tile_http(
    client: &reqwest::Client,
    shared: &Arc<Shared>,
    tx: u32,
    ty: u32,
    layer: usize,
) -> Result<Option<(Vec<u8>, String)>, String> {
    let tpl = &shared.cfg.templates[layer];
    let mut attempt: u32 = 0;

    loop {
        if shared.is_fatal() {
            return Err("aborted".to_string());
        }
        let url = expand_url_tl(tpl, shared.cfg.zoom, tx, ty);
        let resp_res = client.get(&url).send().await;

        let transient_err: String = match resp_res {
            Ok(mut resp) => {
                let status = resp.status().as_u16();
                if status == 404 {
                    shared.report_progress(&url, " (missing)");
                    return Ok(None);
                }
                if retryable_http_status(status) {
                    format!("HTTP {status}")
                } else {
                    let mut body = Vec::new();
                    if let Some(cl) = resp.content_length() {
                        if cl > MAX_TILE_BYTES as u64 {
                            return Err(format!("Can't retrieve {url}: tile exceeds 64 MiB limit"));
                        }
                        body.reserve(cl as usize);
                    }
                    let mut read_err = None;
                    loop {
                        match resp.chunk().await {
                            Ok(Some(chunk)) => {
                                if body.len() + chunk.len() > MAX_TILE_BYTES {
                                    return Err(format!("Can't retrieve {url}: tile exceeds 64 MiB limit"));
                                }
                                body.extend_from_slice(&chunk);
                            }
                            Ok(None) => break,
                            Err(e) => {
                                read_err = Some(e);
                                break;
                            }
                        }
                    }
                    if let Some(e) = read_err {
                        if retryable_reqwest_error(&e) {
                            e.to_string()
                        } else {
                            return Err(format!("Can't retrieve {url}: {e}"));
                        }
                    } else {
                        shared.report_progress(&url, "");
                        let ok_to_cache = (200..=299).contains(&status);
                        return Ok(Some((
                            body,
                            if ok_to_cache { url } else { format!("\0{url}") },
                        )));
                    }
                }
            }
            Err(e) => {
                if retryable_reqwest_error(&e) {
                    e.to_string()
                } else {
                    return Err(format!("Can't retrieve {url}: {e}"));
                }
            }
        };

        if attempt >= shared.cfg.retries {
            return Err(format!("Can't retrieve {url}: {transient_err}"));
        }

        let shift = attempt.min(31);
        let delay = if shared.cfg.retry_delay > (u32::MAX >> shift) {
            u32::MAX
        } else {
            shared.cfg.retry_delay << shift
        };
        {
            let _g = shared.log_mu.lock().unwrap();
            eprintln!(
                "Retrying {url} in {delay} seconds (attempt {} of {})",
                attempt + 2,
                shared.cfg.retries + 1
            );
        }
        attempt += 1;
        tokio::time::sleep(Duration::from_secs(delay as u64)).await;
    }
}

fn writer_loop(shared: Arc<Shared>, pool: Arc<rayon::ThreadPool>) {
    let mut png_writer: Option<PngWriter> = None;
    let mut tiff_writer: Option<GeoTiffWriter> = None;
    let mut cur_spp: usize = 0;

    for bi in 0..shared.nbands {
        let band = &shared.bands[bi % shared.window_size];

        {
            let mut guard = shared.band_mu.lock().unwrap();
            while (band.index.load(Ordering::Acquire) != bi as i32
                || band.remaining.load(Ordering::Acquire) > 0)
                && !shared.is_fatal()
            {
                guard = shared.band_ready_cv.wait(guard).unwrap();
            }
        }

        if shared.is_fatal() {
            break;
        }

        let has_alpha = band.check_has_alpha(shared.cfg.width);

        if bi == 0 {
            cur_spp = match shared.cfg.channel_mode {
                ChannelMode::Rgb => 3,
                ChannelMode::Rgba => 4,
                ChannelMode::Auto => {
                    if has_alpha {
                        4
                    } else if shared.cfg.outfile.is_none() && shared.nbands > shared.window_size {
                        4
                    } else if shared.cfg.outfile.is_none() && shared.nbands > 1 {
                        let mut any_alpha = false;
                        for j in 1..shared.nbands {
                            let bj = &shared.bands[j % shared.window_size];
                            let mut guard = shared.band_mu.lock().unwrap();
                            while (bj.index.load(Ordering::Acquire) != j as i32
                                || bj.remaining.load(Ordering::Acquire) > 0)
                                && !shared.is_fatal()
                            {
                                guard = shared.band_ready_cv.wait(guard).unwrap();
                            }
                            drop(guard);
                            if shared.is_fatal() {
                                break;
                            }
                            if bj.check_has_alpha(shared.cfg.width) {
                                any_alpha = true;
                            }
                        }
                        if shared.is_fatal() {
                            break;
                        }
                        if any_alpha { 4 } else { 3 }
                    } else {
                        3
                    }
                }
            };

            let start_res = match shared.cfg.outfmt {
                OutFormat::Png => {
                    let lvl = shared.cfg.compress_level.unwrap_or(3) as u32;
                    PngWriter::start(
                        shared.cfg.outfile.as_deref(),
                        shared.cfg.width,
                        shared.cfg.height,
                        cur_spp,
                        lvl,
                    )
                    .map(|w| png_writer = Some(w))
                }
                OutFormat::GeoTiff => GeoTiffWriter::start(
                    shared.cfg.outfile.as_deref().unwrap(),
                    shared.cfg.width,
                    shared.cfg.height,
                    cur_spp,
                    shared.cfg.tiff_compression,
                    shared.cfg.compress_level,
                    shared.cfg.px,
                    shared.cfg.py,
                    shared.cfg.minx,
                    shared.cfg.maxy,
                )
                .map(|w| tiff_writer = Some(w)),
            };
            if let Err(e) = start_res {
                shared.set_error(e);
                break;
            }
        } else if has_alpha
            && cur_spp == 3
            && shared.cfg.channel_mode == ChannelMode::Auto
            && shared.cfg.outfile.is_some()
        {
            cur_spp = 4;
            let upg_res = match shared.cfg.outfmt {
                OutFormat::Png => png_writer.as_mut().unwrap().upgrade_to_rgba(&pool),
                OutFormat::GeoTiff => tiff_writer.as_mut().unwrap().upgrade_to_rgba(&pool),
            };
            if let Err(e) = upg_res {
                shared.set_error(e);
                break;
            }
        }

        let band_rows = band.rows.load(Ordering::Relaxed) as usize;
        let band_slice = unsafe { band.as_slice(shared.cfg.width) };
        let write_res = match shared.cfg.outfmt {
            OutFormat::Png => png_writer.as_mut().unwrap().write_band(&pool, band_slice, band_rows),
            OutFormat::GeoTiff => {
                tiff_writer
                    .as_mut()
                    .unwrap()
                    .write_band(&pool, band_slice, bi, band_rows)
            }
        };
        if let Err(e) = write_res {
            shared.set_error(e);
            break;
        }

        // Advance band window and recycle slot
        let new_state = {
            let mut guard = shared.band_mu.lock().unwrap();
            guard.0 = bi + 1;
            let next_bi = bi + shared.window_size;
            if next_bi < shared.nbands {
                let expected = shared.band_expected_tiles(next_bi);
                band.prepare(next_bi, shared.cfg.height, shared.cfg.width, expected);
                guard.1 = next_bi + 1;
            }
            *guard
        };
        let _ = shared.window_tx.send(new_state);
    }

    shared.final_spp.store(cur_spp, Ordering::Relaxed);

    if !shared.is_fatal() {
        let fin_res = match shared.cfg.outfmt {
            OutFormat::Png => png_writer.as_mut().map_or(Ok(()), |w| w.finish()),
            OutFormat::GeoTiff => tiff_writer.as_mut().map_or(Ok(()), |w| w.finish()),
        };
        if let Err(e) = fin_res {
            shared.set_error(e);
        }
    }
}

pub fn run(cfg: Config) -> Result<usize, String> {
    let nbands = cfg.height.div_ceil(BAND_HEIGHT);
    let min_window = cfg.tilesize.div_ceil(BAND_HEIGHT) + 2;
    let mut target_window = min_window.max(4);
    if (cfg.ntx as usize) < cfg.parallel + cfg.threads {
        let extra = (cfg.parallel + cfg.threads).div_ceil(cfg.ntx as usize) + 1;
        target_window = target_window.max(extra).min(16);
    }
    let window_size = target_window.min(nbands);

    let total_tiles = (cfg.ntx as i64) * (cfg.nty as i64) * (cfg.templates.len() as i64);
    let bands: Vec<Band> = (0..window_size).map(|_| Band::new(cfg.width)).collect();

    let (window_tx, mut window_rx) = watch::channel((0usize, window_size));

    let shared = Arc::new(Shared {
        cfg,
        nbands,
        window_size,
        bands,
        band_mu: Mutex::new((0, window_size)),
        band_ready_cv: Condvar::new(),
        window_tx,
        done_tiles: AtomicI64::new(0),
        total_tiles,
        log_mu: Mutex::new(Instant::now() - Duration::from_secs(1)),
        fatal: AtomicBool::new(false),
        fatal_msg: Mutex::new(None),
        pending_decode: AtomicUsize::new(0),
        decode_avail: Notify::new(),
        final_spp: AtomicUsize::new(0),
    });

    for i in 0..window_size {
        let expected = shared.band_expected_tiles(i);
        shared.bands[i].prepare(i, shared.cfg.height, shared.cfg.width, expected);
    }

    let pool = Arc::new(
        rayon::ThreadPoolBuilder::new()
            .num_threads(shared.cfg.threads)
            .build()
            .map_err(|e| format!("Failed to create worker pool: {e}"))?,
    );

    // Spawn dedicated writer thread
    let writer_shared = Arc::clone(&shared);
    let writer_pool = Arc::clone(&pool);
    let writer_handle = std::thread::spawn(move || writer_loop(writer_shared, writer_pool));

    // Build reqwest client
    let mut client_builder = reqwest::Client::builder()
        .user_agent("tile-stitch/2.0.0")
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .pool_max_idle_per_host(shared.cfg.parallel);

    if let Some(ref socks) = shared.cfg.socks5_hostname {
        let proxy_url = if socks.contains("://") {
            socks.clone()
        } else {
            format!("socks5h://{socks}")
        };
        let proxy = reqwest::Proxy::all(&proxy_url)
            .map_err(|e| format!("Invalid SOCKS5 proxy '{socks}': {e}"))?;
        client_builder = client_builder.proxy(proxy);
    }

    let client = client_builder
        .build()
        .map_err(|e| format!("Failed to initialize HTTP client: {e}"))?;

    // Run async coordinator on tokio runtime
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2.min(shared.cfg.threads).max(1))
        .enable_all()
        .build()
        .map_err(|e| format!("Failed to start async runtime: {e}"))?;

    let shared_rt = Arc::clone(&shared);
    let pool_rt = Arc::clone(&pool);
    rt.block_on(async move {
        let (http_tx, mut http_rx) = mpsc::unbounded_channel::<HttpJob>();
        let (done_tx, mut done_rx) = watch::channel(false);
        let sem = Arc::new(Semaphore::new(shared_rt.cfg.parallel));
        let max_pending_decode = shared_rt.cfg.parallel * 2 + shared_rt.cfg.threads * 4;

        // Spawn HTTP dispatcher task
        let http_shared = Arc::clone(&shared_rt);
        let http_pool = Arc::clone(&pool_rt);
        let http_tx_loop = http_tx.clone();
        let http_handle = tokio::spawn(async move {
            let mut handles = Vec::new();
            loop {
                let job = tokio::select! {
                    biased;
                    _ = done_rx.changed() => break,
                    j = http_rx.recv() => match j {
                        Some(j) => j,
                        None => break,
                    }
                };
                if http_shared.is_fatal() {
                    break;
                }
                while http_shared.pending_decode.load(Ordering::Relaxed) >= max_pending_decode
                    && !http_shared.is_fatal()
                {
                    let fut = http_shared.decode_avail.notified();
                    tokio::pin!(fut);
                    fut.as_mut().enable();
                    if http_shared.pending_decode.load(Ordering::Relaxed) < max_pending_decode
                        || http_shared.is_fatal()
                    {
                        break;
                    }
                    fut.await;
                }
                if http_shared.is_fatal() {
                    break;
                }

                let permit = match sem.clone().acquire_owned().await {
                    Ok(p) => p,
                    Err(_) => break,
                };
                let c = client.clone();
                let s = Arc::clone(&http_shared);
                let p = Arc::clone(&http_pool);
                let next_tx = http_tx_loop.clone();
                handles.push(tokio::spawn(async move {
                    let _permit = permit;
                    match fetch_tile_http(&c, &s, job.tx, job.ty, job.layer).await {
                        Ok(None) => {
                            // HTTP 404 missing tile
                            s.mark_tile_complete(job.ty, job.layer == 0);
                            dispatch_next_layer(s, p, next_tx, job.tx, job.ty, job.layer + 1);
                        }
                        Ok(Some((bytes, url_tag))) => {
                            let (can_cache, url) = if let Some(stripped) = url_tag.strip_prefix('\0') {
                                (false, stripped.to_string())
                            } else {
                                (true, url_tag)
                            };
                            let cache_path = if can_cache {
                                s.cfg.cache_dir.as_ref().map(|d| {
                                    cache_path_for(
                                        d,
                                        &s.cfg.templates[job.layer],
                                        s.cfg.zoom,
                                        job.tx,
                                        job.ty,
                                    )
                                })
                            } else {
                                None
                            };
                            s.pending_decode.fetch_add(1, Ordering::Relaxed);
                            let s2 = Arc::clone(&s);
                            let p2 = Arc::clone(&p);
                            p.spawn(move || {
                                let wid = rayon::current_thread_index().unwrap_or(0);
                                decode_and_composite(
                                    &s2,
                                    &bytes,
                                    job.tx,
                                    job.ty,
                                    job.layer,
                                    &url,
                                    cache_path.as_ref(),
                                    wid,
                                );
                                if s2.pending_decode.fetch_sub(1, Ordering::Relaxed)
                                    <= max_pending_decode
                                {
                                    s2.decode_avail.notify_one();
                                }
                                dispatch_next_layer(s2, p2, next_tx, job.tx, job.ty, job.layer + 1);
                            });
                        }
                        Err(e) => {
                            if !s.is_fatal() {
                                s.set_error(e);
                            }
                        }
                    }
                }));
            }
            for h in handles {
                let _ = h.await;
            }
        });

        // Feed Layer 0 tiles row-by-row as the sliding band window advances
        for row in 0..shared_rt.cfg.nty {
            let ty = shared_rt.cfg.ty1 + row;
            let b1 = match shared_rt.tile_band_range(ty) {
                Some((_, b1)) => b1,
                None => continue,
            };

            let _ = window_rx
                .wait_for(|&(_, tail)| shared_rt.is_fatal() || b1 < tail)
                .await;
            if shared_rt.is_fatal() {
                break;
            }

            for col in 0..shared_rt.cfg.ntx {
                if shared_rt.is_fatal() {
                    break;
                }
                while shared_rt.pending_decode.load(Ordering::Relaxed) >= max_pending_decode
                    && !shared_rt.is_fatal()
                {
                    let fut = shared_rt.decode_avail.notified();
                    tokio::pin!(fut);
                    fut.as_mut().enable();
                    if shared_rt.pending_decode.load(Ordering::Relaxed) < max_pending_decode
                        || shared_rt.is_fatal()
                    {
                        break;
                    }
                    fut.await;
                }
                if shared_rt.is_fatal() {
                    break;
                }

                let tx = shared_rt.cfg.tx1 + col;
                if shared_rt.cfg.cache_dir.is_some() {
                    // Check cache on rayon pool in parallel (and keep chaining cached layers right on rayon!)
                    shared_rt.pending_decode.fetch_add(1, Ordering::Relaxed);
                    let s = Arc::clone(&shared_rt);
                    let p = Arc::clone(&pool_rt);
                    let htx = http_tx.clone();
                    pool_rt.spawn(move || {
                        run_cached_chain(s, p, htx, tx, ty, 0, max_pending_decode);
                    });
                } else {
                    let _ = http_tx.send(HttpJob { tx, ty, layer: 0 });
                }
            }
        }

        // Wait until all bands are written (or fatal error), then signal HTTP task to exit
        let _ = window_rx
            .wait_for(|&(nw, _)| shared_rt.is_fatal() || nw >= shared_rt.nbands)
            .await;

        let _ = done_tx.send(true);
        drop(http_tx);
        let _ = http_handle.await;
    });

    let _ = writer_handle.join();

    if shared.is_fatal() {
        let msg = shared
            .fatal_msg
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| "Unknown error".to_string());
        return Err(msg);
    }

    Ok(shared.final_spp.load(Ordering::Relaxed))
}

fn dispatch_next_layer(
    shared: Arc<Shared>,
    pool: Arc<rayon::ThreadPool>,
    http_tx: mpsc::UnboundedSender<HttpJob>,
    tx: u32,
    ty: u32,
    next_layer: usize,
) {
    if next_layer >= shared.cfg.templates.len() || shared.is_fatal() {
        return;
    }
    if shared.cfg.cache_dir.is_some() {
        let max_pending_decode = shared.cfg.parallel * 2 + shared.cfg.threads * 4;
        shared.pending_decode.fetch_add(1, Ordering::Relaxed);
        let p2 = Arc::clone(&pool);
        pool.spawn(move || {
            run_cached_chain(shared, p2, http_tx, tx, ty, next_layer, max_pending_decode);
        });
    } else {
        let _ = http_tx.send(HttpJob {
            tx,
            ty,
            layer: next_layer,
        });
    }
}

/// Fast path for cached tiles: checks cache and decodes/composites consecutive cached layers
/// right on the same rayon worker thread without bouncing through tokio.
fn run_cached_chain(
    shared: Arc<Shared>,
    _pool: Arc<rayon::ThreadPool>,
    http_tx: mpsc::UnboundedSender<HttpJob>,
    tx: u32,
    ty: u32,
    start_layer: usize,
    max_pending_decode: usize,
) {
    let wid = rayon::current_thread_index().unwrap_or(0);
    let cache_dir = shared.cfg.cache_dir.as_ref().unwrap();
    let nurls = shared.cfg.templates.len();

    for layer in start_layer..nurls {
        if shared.is_fatal() {
            break;
        }
        let tpl = &shared.cfg.templates[layer];
        let cp = cache_path_for(cache_dir, tpl, shared.cfg.zoom, tx, ty);
        if let Some(bytes) = cache_load(&cp) {
            let url = expand_url_tl(tpl, shared.cfg.zoom, tx, ty);
            shared.report_progress(&url, " (cached)");
            decode_and_composite(&shared, &bytes, tx, ty, layer, &url, None, wid);
        } else {
            // Cache miss -> hand off to tokio HTTP fetcher
            let _ = http_tx.send(HttpJob { tx, ty, layer });
            break;
        }
    }

    if shared.pending_decode.fetch_sub(1, Ordering::Relaxed) <= max_pending_decode {
        shared.decode_avail.notify_one();
    }
}
