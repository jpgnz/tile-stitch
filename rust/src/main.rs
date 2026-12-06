mod cache;
mod composite;
mod decode;
mod geotiff_writer;
mod pipeline;
mod png_writer;
mod template;

use std::env;
use std::fs::File;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process;

use crate::cache::ensure_cache_dir;
use crate::geotiff_writer::TiffCompression;
use crate::pipeline::{ChannelMode, Config, OutFormat};
use crate::template::UrlTemplate;

const WORLD_BITS: i32 = 40;
const MAX_ZOOM: i32 = WORLD_BITS - 8;
const MAX_TILESIZE: u32 = 8192;
const MAX_DIMENSION: u64 = 1 << 24;

fn usage(prog: &str) {
    eprintln!("Usage: {prog} [options] minlat minlon maxlat maxlon zoom http://whatever/{{z}}/{{x}}/{{y}}.png ...");
    eprintln!("Usage: {prog} [options] -c lat lon width height zoom http://whatever/{{z}}/{{x}}/{{y}}.png ...");
    eprintln!("Options:");
    eprintln!("  -o outfile                   output file (PNG is written to stdout if omitted)");
    eprintln!("  -f png|geotiff               output format (default png)");
    eprintln!("  -w                           also write a world file");
    eprintln!("  -s size, -t size             tile size in pixels (default 256)");
    eprintln!("  --socks5-hostname host:port  fetch tiles through a SOCKS5 proxy");
    eprintln!("  --retry count                retries for transient failures (default 0)");
    eprintln!("  --retry-delay seconds        initial retry delay (default 1)");
    eprintln!("  --parallel n                 concurrent tile downloads (default 8)");
    eprintln!("  --threads n                  worker threads (default: all CPUs, max 256)");
    eprintln!("  --cache-dir dir              reuse tiles from, and store tiles in, dir");
    eprintln!("  --compress-level n           PNG 0-9 (default 3), TIFF deflate 1-9, TIFF zstd 1-22");
    eprintln!("  --tiff-compression type      lzw (default), deflate, zstd, or none");
    eprintln!("  --channels auto|rgb|rgba     output channels (default auto)");
}

fn parse_u32(name: &str, val: &str) -> u32 {
    val.parse::<u32>().unwrap_or_else(|_| {
        eprintln!("Invalid {name}: {val}");
        process::exit(1);
    })
}

fn parse_ranged(name: &str, val: &str, min: u32, max: u32) -> u32 {
    let v = parse_u32(name, val);
    if v < min || v > max {
        eprintln!("Invalid {name}: {val} (must be {min} to {max})");
        process::exit(1);
    }
    v
}

fn parse_f64(name: &str, val: &str) -> f64 {
    match val.parse::<f64>() {
        Ok(v) if v.is_finite() => v,
        _ => {
            eprintln!("Invalid {name}: {val}");
            process::exit(1);
        }
    }
}

fn clamp_world(v: f64, n: f64) -> u64 {
    if !(v >= 0.0) {
        return 0;
    }
    if v >= n {
        return (n as u64) - 1;
    }
    v as u64
}

fn latlon2tile(lat: f64, lon: f64, zoom: i32) -> (u64, u64) {
    let lat_rad = lat * std::f64::consts::PI / 180.0;
    let n = (2.0f64).powi(zoom);
    let x = clamp_world(n * ((lon + 180.0) / 360.0), n);
    let y = clamp_world(
        n * (1.0 - ((lat_rad.tan() + 1.0 / lat_rad.cos()).ln() / std::f64::consts::PI)) / 2.0,
        n,
    );
    (x, y)
}

fn tile2latlon(x: u64, y: u64, zoom: i32) -> (f64, f64) {
    let n = (2.0f64).powi(zoom);
    let lon = 360.0 * (x as f64) / n - 180.0;
    let m = std::f64::consts::PI * (1.0 - 2.0 * (y as f64) / n);
    // Avoid libm sinh@GLIBC_2.44 for compatibility with older glibc (e.g. Ubuntu)
    let lat_rad = (0.5 * (m.exp() - (-m).exp())).atan();
    let lat = lat_rad * 180.0 / std::f64::consts::PI;
    (lat, lon)
}

fn projectlatlon(lat: f64, lon: f64) -> (f64, f64) {
    const ORIGINSHIFT: f64 = 20037508.342789244;
    let x = lon * ORIGINSHIFT / 180.0;
    let y = ((90.0 + lat) * std::f64::consts::PI / 360.0).tan().ln()
        / (std::f64::consts::PI / 180.0)
        * ORIGINSHIFT
        / 180.0;
    (x, y)
}

fn write_worldfile(outfile: &Path, outfmt: OutFormat, px: f64, py: f64, minx: f64, maxy: f64) {
    let ext = match outfmt {
        OutFormat::GeoTiff => ".tfw",
        OutFormat::Png => ".pnw",
    };

    let s = outfile.to_string_lossy();
    let base_start = s.rfind('/').map_or(0, |i| i + 1);
    let base = &s[base_start..];
    let stem = match base.rfind('.') {
        Some(dot) if dot > 0 => &s[..base_start + dot],
        _ => &s[..],
    };
    let wf_path = format!("{stem}{ext}");

    let vals = [px, 0.0, 0.0, -py, minx + px * 0.5, maxy - py * 0.5];
    let mut f = File::create(&wf_path).unwrap_or_else(|_| {
        eprintln!("Failed to open World File `{wf_path}'");
        process::exit(1);
    });
    for v in vals {
        if let Err(e) = writeln!(f, "{v:24.10}") {
            eprintln!("Failed to write World File `{wf_path}': {e}");
            process::exit(1);
        }
    }
    eprintln!("World file written to '{wf_path}'.");
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let prog = args.first().map_or("stitch", String::as_str);

    let mut outfile: Option<PathBuf> = None;
    let mut tilesize: u32 = 256;
    let mut centered = false;
    let mut outfmt = OutFormat::Png;
    let mut writeworldfile = false;
    let mut socks5_hostname: Option<String> = None;
    let mut retries: u32 = 0;
    let mut retry_delay: u32 = 1;
    let mut parallel: u32 = 8;
    let mut threads: u32 = 0;
    let mut cache_dir: Option<PathBuf> = None;
    let mut compress_level: Option<i32> = None;
    let mut tiff_compression = TiffCompression::Lzw;
    let mut channel_mode = ChannelMode::Auto;

    let mut positional: Vec<String> = Vec::new();
    let mut i = 1;
    let mut end_of_opts = false;

    while i < args.len() {
        let arg = &args[i];
        if end_of_opts || !arg.starts_with('-') || arg == "-" {
            positional.push(arg.clone());
            i += 1;
            continue;
        }
        if arg == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, inline_val) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (long, None),
            };
            let take_val = |idx: &mut usize, inline: Option<&str>| -> String {
                if let Some(v) = inline {
                    v.to_string()
                } else {
                    *idx += 1;
                    if *idx >= args.len() {
                        usage(prog);
                        process::exit(1);
                    }
                    args[*idx].clone()
                }
            };
            match name {
                "socks5-hostname" => socks5_hostname = Some(take_val(&mut i, inline_val)),
                "retry" => retries = parse_u32("retry count", &take_val(&mut i, inline_val)),
                "retry-delay" => retry_delay = parse_u32("retry delay", &take_val(&mut i, inline_val)),
                "parallel" => parallel = parse_ranged("parallel download count", &take_val(&mut i, inline_val), 1, 1024),
                "threads" => threads = parse_ranged("thread count", &take_val(&mut i, inline_val), 1, 256),
                "cache-dir" => cache_dir = Some(PathBuf::from(take_val(&mut i, inline_val))),
                "compress-level" => {
                    compress_level = Some(parse_ranged("compression level", &take_val(&mut i, inline_val), 0, 22) as i32);
                }
                "tiff-compression" => {
                    let v = take_val(&mut i, inline_val);
                    tiff_compression = match v.as_str() {
                        "lzw" => TiffCompression::Lzw,
                        "deflate" => TiffCompression::Deflate,
                        "zstd" => TiffCompression::Zstd,
                        "none" => TiffCompression::None,
                        _ => {
                            eprintln!("Unknown TIFF compression: {v}");
                            process::exit(1);
                        }
                    };
                }
                "channels" => {
                    let v = take_val(&mut i, inline_val);
                    channel_mode = match v.as_str() {
                        "auto" => ChannelMode::Auto,
                        "rgb" => ChannelMode::Rgb,
                        "rgba" => ChannelMode::Rgba,
                        _ => {
                            eprintln!("Unknown channels mode: {v}");
                            process::exit(1);
                        }
                    };
                }
                _ => {
                    usage(prog);
                    process::exit(1);
                }
            }
            i += 1;
            continue;
        }

        let bytes = arg.as_bytes();
        let mut j = 1;
        while j < bytes.len() {
            let ch = bytes[j] as char;
            let take_short_val = |idx: &mut usize, j_pos: usize| -> String {
                if j_pos + 1 < bytes.len() {
                    arg[j_pos + 1..].to_string()
                } else {
                    *idx += 1;
                    if *idx >= args.len() {
                        usage(prog);
                        process::exit(1);
                    }
                    args[*idx].clone()
                }
            };
            match ch {
                'o' => {
                    outfile = Some(PathBuf::from(take_short_val(&mut i, j)));
                    break;
                }
                's' | 't' => {
                    tilesize = parse_ranged("tile size", &take_short_val(&mut i, j), 1, MAX_TILESIZE);
                    break;
                }
                'f' => {
                    let v = take_short_val(&mut i, j);
                    outfmt = match v.as_str() {
                        "png" => OutFormat::Png,
                        "geotiff" => OutFormat::GeoTiff,
                        _ => {
                            eprintln!("Unknown output format: {v}");
                            process::exit(1);
                        }
                    };
                    break;
                }
                'c' => centered = true,
                'w' => writeworldfile = true,
                _ => {
                    usage(prog);
                    process::exit(1);
                }
            }
            j += 1;
        }
        i += 1;
    }

    if positional.len() < 6 {
        usage(prog);
        process::exit(1);
    }

    let mut minlat = parse_f64("latitude", &positional[0]);
    let mut minlon = parse_f64("longitude", &positional[1]);
    let mut maxlat = if centered { 0.0 } else { parse_f64("maxlat", &positional[2]) };
    let mut maxlon = if centered { 0.0 } else { parse_f64("maxlon", &positional[3]) };
    let zoom: i32 = positional[4].parse().unwrap_or(-1);

    if !(0..=MAX_ZOOM).contains(&zoom) {
        eprintln!("Zoom {zoom} out of range (0 to {MAX_ZOOM})");
        process::exit(1);
    }

    match outfmt {
        OutFormat::Png => {
            if let Some(lvl) = compress_level {
                if lvl > 9 {
                    eprintln!("PNG compression level must be 0 to 9");
                    process::exit(1);
                }
            } else {
                compress_level = Some(3);
            }
            if outfile.is_none() && std::io::stdout().is_terminal() {
                eprintln!("Didn't specify -o and standard output is a terminal");
                process::exit(1);
            }
        }
        OutFormat::GeoTiff => {
            if outfile.is_none() {
                eprintln!("Can't write TIFF to stdout, sorry");
                process::exit(1);
            }
            if let Some(lvl) = compress_level {
                if tiff_compression == TiffCompression::Deflate && !(1..=9).contains(&lvl) {
                    eprintln!("Deflate compression level must be 1 to 9");
                    process::exit(1);
                }
                if lvl == 0
                    && tiff_compression != TiffCompression::Lzw
                    && tiff_compression != TiffCompression::None
                {
                    eprintln!("TIFF compression level must be at least 1");
                    process::exit(1);
                }
            }
        }
    }

    if writeworldfile && outfile.is_none() {
        eprintln!("Can't write a worldfile when writing to stdout");
        writeworldfile = false;
    }

    if let Some(ref dir) = cache_dir {
        if let Err(e) = ensure_cache_dir(dir) {
            eprintln!("{e}");
            process::exit(1);
        }
    }

    let mut templates = Vec::with_capacity(positional.len() - 5);
    for u in &positional[5..] {
        match UrlTemplate::parse(u) {
            Ok(t) => templates.push(t),
            Err(e) => {
                eprintln!("{e}");
                process::exit(1);
            }
        }
    }

    let world_max: u64 = (1u64 << WORLD_BITS) - 1;
    let shift = WORLD_BITS - zoom;
    let pshift = shift - 8;

    let (x1, y1, x2, y2) = if centered {
        let (cx, cy) = latlon2tile(minlat, minlon, WORLD_BITS);
        let width_arg: i64 = positional[2].parse().unwrap_or(0);
        let height_arg: i64 = positional[3].parse().unwrap_or(0);
        if width_arg <= 0
            || height_arg <= 0
            || width_arg as u64 > MAX_DIMENSION
            || height_arg as u64 > MAX_DIMENSION
        {
            eprintln!("Width/height out of range: {width_arg} {height_arg}");
            process::exit(1);
        }
        let hw = ((width_arg as u64) << pshift) / 2;
        let hh = ((height_arg as u64) << pshift) / 2;
        let x1 = cx.saturating_sub(hw);
        let y1 = cy.saturating_sub(hh);
        let x2 = if world_max - cx > hw { cx + hw } else { world_max };
        let y2 = if world_max - cy > hh { cy + hh } else { world_max };
        let (n_maxlat, n_minlon) = tile2latlon(x1, y1, WORLD_BITS);
        let (n_minlat, n_maxlon) = tile2latlon(x2, y2, WORLD_BITS);
        maxlat = n_maxlat;
        minlon = n_minlon;
        minlat = n_minlat;
        maxlon = n_maxlon;
        (x1, y1, x2, y2)
    } else {
        let (x1, y1) = latlon2tile(maxlat, minlon, WORLD_BITS);
        let (x2, y2) = latlon2tile(minlat, maxlon, WORLD_BITS);
        (x1, y1, x2, y2)
    };

    if x2 < x1 || y2 < y1 {
        eprintln!("Empty area: check that the bounding box is minlat minlon maxlat maxlon");
        process::exit(1);
    }
    let dx_px = (x2 >> pshift) - (x1 >> pshift);
    let dy_px = (y2 >> pshift) - (y1 >> pshift);
    if dx_px > MAX_DIMENSION * 256 / (tilesize as u64)
        || dy_px > MAX_DIMENSION * 256 / (tilesize as u64)
    {
        eprintln!("Raster dimensions out of range (max {MAX_DIMENSION})");
        process::exit(1);
    }
    let width = (dx_px * (tilesize as u64) / 256) as usize;
    let height = (dy_px * (tilesize as u64) / 256) as usize;
    if width == 0 || height == 0 {
        eprintln!("Empty area: check that the bounding box is minlat minlon maxlat maxlon");
        process::exit(1);
    }

    let xa = (((x1 >> pshift) & 0xFF) * (tilesize as u64) / 256) as usize;
    let ya = (((y1 >> pshift) & 0xFF) * (tilesize as u64) / 256) as usize;

    // Derive exact contributing tile range from the half-open pixel rectangle [0, width) x [0, height)
    let tx1 = (x1 >> shift) as u32;
    let ty1 = (y1 >> shift) as u32;
    let ntx = ((xa + width - 1) / (tilesize as usize) + 1) as u32;
    let nty = ((ya + height - 1) / (tilesize as usize) + 1) as u32;
    let tx2 = tx1 + ntx - 1;
    let ty2 = ty1 + nty - 1;

    let (minx, miny) = projectlatlon(minlat, minlon);
    let (maxx, maxy) = projectlatlon(maxlat, maxlon);

    eprintln!("==Geodetic Bounds  (EPSG:4326): {minlat},{minlon} to {maxlat},{maxlon}");
    eprintln!("==Projected Bounds (EPSG:3857): {miny},{minx} to {maxy},{maxx}");
    eprintln!("==Zoom Level: {zoom}");
    eprintln!("==Upper Left Tile: x:{tx1} y:{ty1}");
    eprintln!("==Lower Right Tile: x:{tx2} y:{ty2}");
    eprintln!("==Raster Size: {width}x{height}");

    let px = (maxx - minx) / (width as f64);
    let py = (maxy - miny).abs() / (height as f64);
    eprintln!("==Pixel Size: x:{px} y:{py}");

    let total_tiles = (ntx as u64) * (nty as u64) * (templates.len() as u64);
    let requested_threads = if threads == 0 {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .clamp(1, 256)
    } else {
        threads as usize
    };
    let effective_threads = requested_threads.min(total_tiles.max(1) as usize).max(1);

    let cfg = Config {
        width,
        height,
        tilesize: tilesize as usize,
        zoom,
        tx1,
        ty1,
        ntx,
        nty,
        xa: xa as isize,
        ya: ya as isize,
        templates,
        cache_dir,
        outfmt,
        outfile: outfile.clone(),
        compress_level,
        tiff_compression,
        channel_mode,
        px,
        py,
        minx,
        maxy,
        parallel: parallel as usize,
        threads: effective_threads,
        retries,
        retry_delay,
        socks5_hostname,
    };

    match pipeline::run(cfg) {
        Ok(final_spp) => {
            eprintln!(
                "==Output Channels: {}",
                if final_spp == 3 { "RGB (fully opaque)" } else { "RGBA" }
            );
            match outfmt {
                OutFormat::Png => {
                    eprintln!(
                        "Output PNG: {}",
                        outfile
                            .as_ref()
                            .map_or_else(|| "stdout".to_string(), |p| p.display().to_string())
                    );
                }
                OutFormat::GeoTiff => {
                    eprintln!("Output TIFF: {}", outfile.as_ref().unwrap().display());
                }
            }
            if writeworldfile {
                write_worldfile(outfile.as_ref().unwrap(), outfmt, px, py, minx, maxy);
            }
        }
        Err(e) => {
            eprintln!("{e}");
            process::exit(1);
        }
    }
}
