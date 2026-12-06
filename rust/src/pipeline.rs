use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;

use crate::cache::{cache_load, cache_path_for, cache_store, MAX_TILE_BYTES};
use crate::composite::{composite_into_bands, Band, BAND_HEIGHT};
use crate::decode::{decode_tile, DecodedTile};
use crate::geotiff_writer::{GeoTiffWriter, TiffCompression};
use crate::png_writer::PngWriter;
use crate::template::UrlTemplate;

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
    track_opacity: bool,
    expected_tiles: Vec<i32>,
    bands: Vec<Band>,
    band_mu: Mutex<(usize, usize)>, // (next_write_band, window_tail_band)
    band_ready_cv: Condvar,
    window_tx: watch::Sender<(usize, usize)>,
    done_tiles: AtomicI64,
    total_tiles: i64,
    start_time: Instant,
    last_log_ms: AtomicU64,
    log_mu: Mutex<()>,
    fatal: AtomicBool,
    fatal_msg: Mutex<Option<String>>,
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
    }

    #[inline]
    fn is_fatal(&self) -> bool {
        self.fatal.load(Ordering::Acquire)
    }

    fn report_progress<F: FnOnce() -> String>(&self, make_url: F, note: &str) {
        let done = self.done_tiles.fetch_add(1, Ordering::Relaxed) + 1;
        let is_last = done >= self.total_tiles;
        let now_ms = self.start_time.elapsed().as_millis() as u64;
        if !is_last {
            let prev = self.last_log_ms.load(Ordering::Relaxed);
            if prev != 0 && now_ms.saturating_sub(prev) < 100 {
                return;
            }
        }
        let _g = self.log_mu.lock().unwrap();
        let prev = self.last_log_ms.load(Ordering::Relaxed);
        if is_last || prev == 0 || now_ms.saturating_sub(prev) >= 100 {
            self.last_log_ms.store(now_ms.max(1), Ordering::Relaxed);
            let url = make_url();
            eprintln!(
                "{:0.2}%: {}{}",
                100.0 * (done as f64) / (self.total_tiles as f64),
                url,
                note
            );
        }
    }

    fn tile_band_range(&self, ty: u32) -> Option<(usize, usize)> {
        let yoff = ((ty - self.cfg.ty1) as isize) * (self.cfg.tilesize as isize) - self.cfg.ya;
        let y0 = yoff.max(0) as usize;
        let y1 = (yoff + self.cfg.tilesize as isize).min(self.cfg.height as isize);
        if y1 <= y0 as isize {
            return None;
        }
        Some((y0 / BAND_HEIGHT, ((y1 as usize) - 1) / BAND_HEIGHT))
    }

    fn mark_tile_complete(&self, ty: u32, missing_on_layer0: bool) {
        if let Some((b0, b1)) = self.tile_band_range(ty) {
            let mut notify = false;
            for bi in b0..=b1 {
                let band = &self.bands[bi % self.window_size];
                if missing_on_layer0 && self.track_opacity {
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
                // Safety: Coordinator guarantees overlapping bands are live in the window,
                // and layers for a given (tx, ty) are strictly serialized.
                unsafe {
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
                        shared.track_opacity,
                    );
                }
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
    err.is_timeout() || err.is_connect() || err.is_body() || err.is_decode()
}

struct HttpJob {
    tx: u32,
    ty: u32,
    layer: usize,
}

enum FetchOutcome {
    Missing,
    Data { bytes: Vec<u8>, url: String },
}

async fn fetch_tile_http(
    client: &reqwest::Client,
    sem: &Arc<Semaphore>,
    shared: &Arc<Shared>,
    tx: u32,
    ty: u32,
    layer: usize,
) -> Result<FetchOutcome, String> {
    let tpl = &shared.cfg.templates[layer];
    let url = tpl.expand(shared.cfg.zoom, tx, ty);
    let mut attempt: u32 = 0;

    loop {
        if shared.is_fatal() {
            return Err("aborted".to_string());
        }

        // Acquire download concurrency permit only for the active transfer, never across backoff sleep
        let permit = sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| "aborted".to_string())?;

        if shared.is_fatal() {
            return Err("aborted".to_string());
        }

        let transient_err: String = match client.get(&url).send().await {
            Ok(mut resp) => {
                let status = resp.status().as_u16();
                if status == 404 {
                    drop(permit);
                    shared.report_progress(|| url.clone(), " (missing)");
                    return Ok(FetchOutcome::Missing);
                }
                if retryable_http_status(status) {
                    format!("HTTP {status}")
                } else if !(200..=299).contains(&status) {
                    return Err(format!("Can't retrieve {url}: HTTP {status}"));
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
                                    return Err(format!(
                                        "Can't retrieve {url}: tile exceeds 64 MiB limit"
                                    ));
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
                        drop(permit);
                        shared.report_progress(|| url.clone(), "");
                        return Ok(FetchOutcome::Data { bytes: body, url });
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

        // Release permit before sleeping so other tiles continue downloading
        drop(permit);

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

fn wait_band_ready(shared: &Shared, bi: usize) -> bool {
    let band = &shared.bands[bi % shared.window_size];
    let mut guard = shared.band_mu.lock().unwrap();
    while (band.index.load(Ordering::Acquire) != bi as i32
        || band.remaining.load(Ordering::Acquire) > 0)
        && !shared.is_fatal()
    {
        guard = shared.band_ready_cv.wait(guard).unwrap();
    }
    !shared.is_fatal()
}

fn writer_loop(shared: Arc<Shared>, pool: Arc<rayon::ThreadPool>) {
    let mut png_writer: Option<PngWriter> = None;
    let mut tiff_writer: Option<GeoTiffWriter> = None;
    let mut cur_spp: usize = 0;

    for bi in 0..shared.nbands {
        if !wait_band_ready(&shared, bi) {
            break;
        }

        if bi == 0 {
            cur_spp = match shared.cfg.channel_mode {
                ChannelMode::Rgb => 3,
                ChannelMode::Rgba => 4,
                ChannelMode::Auto => {
                    if shared.nbands <= shared.window_size {
                        // Entire image fits in the live band window: determine exact global opacity
                        let mut any_alpha = unsafe { shared.bands[0].check_has_alpha() };
                        for j in 1..shared.nbands {
                            if !wait_band_ready(&shared, j) {
                                break;
                            }
                            if unsafe { shared.bands[j].check_has_alpha() } {
                                any_alpha = true;
                            }
                        }
                        if shared.is_fatal() {
                            break;
                        }
                        if any_alpha { 4 } else { 3 }
                    } else {
                        // Multi-window streaming export: stream RGBA without rewriting files
                        4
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
        }

        let band = &shared.bands[bi % shared.window_size];
        let band_rows = band.rows.load(Ordering::Relaxed) as usize;
        let band_slice = unsafe { band.as_slice() };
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

        // Zero and prepare the recycled band slot outside band_mu (writer owns it exclusively
        // until window_tail_band advances)
        let next_bi = bi + shared.window_size;
        if next_bi < shared.nbands {
            let expected = shared.expected_tiles[next_bi];
            unsafe {
                band.prepare(next_bi, shared.cfg.height, expected);
            }
        }

        let new_state = {
            let mut guard = shared.band_mu.lock().unwrap();
            guard.0 = bi + 1;
            if next_bi < shared.nbands {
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

    // Compute exact expected tile count per band and maximum band span in a single pass
    let mut expected_tiles = vec![0i32; nbands];
    let mut max_span: usize = 1;
    let nurls = cfg.templates.len() as i32;
    for row in 0..cfg.nty {
        let yoff = (row as isize) * (cfg.tilesize as isize) - cfg.ya;
        let y0 = yoff.max(0) as usize;
        let y1 = (yoff + cfg.tilesize as isize).min(cfg.height as isize);
        if y1 <= y0 as isize {
            continue;
        }
        let b0 = y0 / BAND_HEIGHT;
        let b1 = ((y1 as usize) - 1) / BAND_HEIGHT;
        max_span = max_span.max(b1 - b0 + 1);
        for item in expected_tiles.iter_mut().take(b1 + 1).skip(b0) {
            *item += (cfg.ntx as i32) * nurls;
        }
    }

    // Window must always fit the widest tile row span (+1 for lookahead), never capped below min_window
    let min_window = max_span + 1;
    let lookahead = if (cfg.ntx as usize) < cfg.parallel + cfg.threads {
        ((cfg.parallel + cfg.threads).div_ceil(cfg.ntx as usize) + 1).min(16)
    } else {
        4
    };
    let window_size = min_window.max(lookahead).min(nbands);
    let track_opacity = cfg.channel_mode == ChannelMode::Auto && nbands <= window_size;

    let total_tiles = (cfg.ntx as i64) * (cfg.nty as i64) * (cfg.templates.len() as i64);
    let bands: Vec<Band> = (0..window_size).map(|_| Band::new(cfg.width)).collect();

    let (window_tx, mut window_rx) = watch::channel((0usize, window_size));

    let shared = Arc::new(Shared {
        cfg,
        nbands,
        window_size,
        track_opacity,
        expected_tiles,
        bands,
        band_mu: Mutex::new((0, window_size)),
        band_ready_cv: Condvar::new(),
        window_tx,
        done_tiles: AtomicI64::new(0),
        total_tiles,
        start_time: Instant::now(),
        last_log_ms: AtomicU64::new(0),
        log_mu: Mutex::new(()),
        fatal: AtomicBool::new(false),
        fatal_msg: Mutex::new(None),
        final_spp: AtomicUsize::new(0),
    });

    for i in 0..window_size {
        unsafe {
            shared.bands[i].prepare(i, shared.cfg.height, shared.expected_tiles[i]);
        }
    }

    let pool = Arc::new(
        rayon::ThreadPoolBuilder::new()
            .num_threads(shared.cfg.threads)
            .build()
            .map_err(|e| format!("Failed to create worker pool: {e}"))?,
    );

    let writer_shared = Arc::clone(&shared);
    let writer_pool = Arc::clone(&pool);
    let writer_handle = std::thread::spawn(move || writer_loop(writer_shared, writer_pool));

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

    // Single-threaded Tokio runtime on the calling thread is plenty for HTTP I/O
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Failed to start async runtime: {e}"))?;

    let shared_rt = Arc::clone(&shared);
    let pool_rt = Arc::clone(&pool);
    rt.block_on(async move {
        let (http_tx, mut http_rx) = mpsc::unbounded_channel::<HttpJob>();
        let (done_tx, mut done_rx) = watch::channel(false);
        let http_sem = Arc::new(Semaphore::new(shared_rt.cfg.parallel));
        let decode_sem = Arc::new(Semaphore::new(
            shared_rt.cfg.parallel * 2 + shared_rt.cfg.threads * 4,
        ));

        let http_shared = Arc::clone(&shared_rt);
        let http_pool = Arc::clone(&pool_rt);
        let http_tx_loop = http_tx.clone();
        let decode_sem_http = Arc::clone(&decode_sem);

        let http_handle = tokio::spawn(async move {
            let mut join_set: JoinSet<()> = JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    _ = done_rx.changed() => {
                        if http_shared.is_fatal() {
                            join_set.abort_all();
                        }
                        break;
                    }
                    Some(_) = join_set.join_next(), if !join_set.is_empty() => {
                        if http_shared.is_fatal() {
                            join_set.abort_all();
                            break;
                        }
                    }
                    maybe_job = http_rx.recv() => {
                        let Some(job) = maybe_job else { break; };
                        if http_shared.is_fatal() {
                            join_set.abort_all();
                            break;
                        }
                        let c = client.clone();
                        let hsem = Arc::clone(&http_sem);
                        let dsem = Arc::clone(&decode_sem_http);
                        let s = Arc::clone(&http_shared);
                        let p = Arc::clone(&http_pool);
                        let next_tx = http_tx_loop.clone();

                        join_set.spawn(async move {
                            match fetch_tile_http(&c, &hsem, &s, job.tx, job.ty, job.layer).await {
                                Ok(FetchOutcome::Missing) => {
                                    s.mark_tile_complete(job.ty, job.layer == 0);
                                    dispatch_next_layer(s, p, next_tx, dsem, job.tx, job.ty, job.layer + 1);
                                }
                                Ok(FetchOutcome::Data { bytes, url }) => {
                                    let Ok(decode_permit) = dsem.clone().acquire_owned().await else {
                                        return;
                                    };
                                    let cache_path = s.cfg.cache_dir.as_ref().map(|d| {
                                        cache_path_for(
                                            d,
                                            &s.cfg.templates[job.layer],
                                            s.cfg.zoom,
                                            job.tx,
                                            job.ty,
                                        )
                                    });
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
                                        drop(decode_permit);
                                        dispatch_next_layer(s2, p2, next_tx, dsem, job.tx, job.ty, job.layer + 1);
                                    });
                                }
                                Err(e) => {
                                    if !s.is_fatal() {
                                        s.set_error(e);
                                    }
                                }
                            }
                        });
                    }
                }
            }
            if http_shared.is_fatal() {
                join_set.abort_all();
            }
            while join_set.join_next().await.is_some() {}
        });

        // Feed Layer 0 tiles row-by-row as the sliding band window advances
        for row in 0..shared_rt.cfg.nty {
            let ty = shared_rt.cfg.ty1 + row;
            let Some((_, b1)) = shared_rt.tile_band_range(ty) else {
                continue;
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
                let tx = shared_rt.cfg.tx1 + col;
                if shared_rt.cfg.cache_dir.is_some() {
                    let Ok(permit) = decode_sem.clone().acquire_owned().await else {
                        break;
                    };
                    let s = Arc::clone(&shared_rt);
                    let htx = http_tx.clone();
                    pool_rt.spawn(move || {
                        run_cached_chain(s, htx, tx, ty, 0, permit);
                    });
                } else {
                    let _ = http_tx.send(HttpJob { tx, ty, layer: 0 });
                }
            }
        }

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
    decode_sem: Arc<Semaphore>,
    tx: u32,
    ty: u32,
    next_layer: usize,
) {
    if next_layer >= shared.cfg.templates.len() || shared.is_fatal() {
        return;
    }
    if shared.cfg.cache_dir.is_some() {
        if let Ok(permit) = decode_sem.clone().try_acquire_owned() {
            pool.spawn(move || {
                run_cached_chain(shared, http_tx, tx, ty, next_layer, permit);
            });
            return;
        }
        // Fallback if semaphore momentarily full: run inline on current rayon thread
        let wid = rayon::current_thread_index().unwrap_or(0);
        let cache_dir = shared.cfg.cache_dir.as_ref().unwrap();
        let tpl = &shared.cfg.templates[next_layer];
        let cp = cache_path_for(cache_dir, tpl, shared.cfg.zoom, tx, ty);
        if let Some(bytes) = cache_load(&cp) {
            let url = tpl.expand(shared.cfg.zoom, tx, ty);
            shared.report_progress(|| url.clone(), " (cached)");
            decode_and_composite(&shared, &bytes, tx, ty, next_layer, &url, None, wid);
            dispatch_next_layer(shared, pool, http_tx, decode_sem, tx, ty, next_layer + 1);
        } else {
            let _ = http_tx.send(HttpJob {
                tx,
                ty,
                layer: next_layer,
            });
        }
    } else {
        let _ = http_tx.send(HttpJob {
            tx,
            ty,
            layer: next_layer,
        });
    }
}

fn run_cached_chain(
    shared: Arc<Shared>,
    http_tx: mpsc::UnboundedSender<HttpJob>,
    tx: u32,
    ty: u32,
    start_layer: usize,
    _permit: OwnedSemaphorePermit,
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
            shared.report_progress(|| tpl.expand(shared.cfg.zoom, tx, ty), " (cached)");
            let url_for_err = tpl.expand(shared.cfg.zoom, tx, ty);
            decode_and_composite(&shared, &bytes, tx, ty, layer, &url_for_err, None, wid);
        } else {
            let _ = http_tx.send(HttpJob { tx, ty, layer });
            break;
        }
    }
}
