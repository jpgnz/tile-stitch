tile-stitch
===========

Stitch together and crop map tiles for any bounding box or center coordinate.

Tiles are fetched from one or more web map services in PNG or JPEG format and written out as PNG or a tiled, georeferenced TIFF (GeoTIFF, EPSG:3857). Optionally, a separate worldfile (`.pnw` or `.tfw`) can be written alongside the image.

Implementations
---------------

This repository contains two implementations with matching CLI flags, output formats, and shared tile cache layout:

  * `rust/`: Native Rust implementation (produces a standalone binary linking only `libc`, `libm`, and `libgcc_s`).
  * `c/`: C implementation linking system imaging and compression libraries (`libcurl`, `libjpeg`, `libpng`, `zlib-ng`, `libzstd`, `libtiff`, `libgeotiff`).

Both process images in streaming 256-row bands (memory scales with `width * 256 * 4 * window_bands` rather than full image height), read tile caches in parallel, pipeline multi-layer tiles per coordinate, and encode PNG strips and GeoTIFF tiles across worker threads.

Examples
--------

Standard OpenStreetMap tiles at zoom level 10 for the San Francisco Bay Area:

    $ ./stitch -o baymodel.png -- 37.371794 -122.917099 38.226853 -121.564407 10 https://tile.openstreetmap.org/{z}/{x}/{y}.png

The same area as a Zstd-compressed GeoTIFF with a `.tfw` world file:

    $ ./stitch -f geotiff --tiff-compression zstd -w -o baymodel.tif -- 37.371794 -122.917099 38.226853 -121.564407 10 https://tile.openstreetmap.org/{z}/{x}/{y}.png

Centered 1216x320 aerial image of Auckland from LINZ Basemaps (New Zealand) at zoom level 16 with retries:

    $ ./stitch -o auckland.png -c -s 256 --retry 3 -- -36.8485 174.7633 1216 320 16 "https://basemaps.linz.govt.nz/v1/tiles/aerial/WebMercatorQuad/{z}/{x}/{y}.png?api=YOUR_LINZ_API_KEY"

Centered 1200x630 aerial image of Wellington from LINZ Basemaps at zoom level 18, reusing a local tile cache (tiles are downloaded on the first run and read from disk on later runs):

    $ ./stitch --cache-dir ./tile-cache -o wellington.png -c -s 256 --retry 3 -- -41.2865 174.7762 1200 630 18 "https://basemaps.linz.govt.nz/v1/tiles/aerial/WebMercatorQuad/{z}/{x}/{y}.png?api=YOUR_LINZ_API_KEY"

Larger LINZ Basemaps aerial GeoTIFF with a shared cache (populated by either the C or Rust binary and reused by the other):

    $ ./stitch --cache-dir ./tile-cache -f geotiff --tiff-compression zstd --channels rgb -w -o wellington.tif -- -41.32 174.74 -41.26 174.81 17 "https://basemaps.linz.govt.nz/v1/tiles/aerial/WebMercatorQuad/{z}/{x}/{y}.png?api=YOUR_LINZ_API_KEY"

512x512 retina tiles around Köln:

    $ ./stitch -o köln.png -s 512 -- 50.88 6.88 50.98 7.04 14 https://example.org/tiles/{z}/{x}/{y}@2x.png

Retrieving tiles through a SOCKS5 proxy (resolving hostnames through the proxy) with retries:

    $ ./stitch --socks5-hostname 127.0.0.1:9150 --retry 3 -o map.png -- 37.77 -122.43 37.78 -122.42 15 https://tile.openstreetmap.org/{z}/{x}/{y}.png

Usage and Format
----------------

Bounding-box mode:

    stitch [options] minlat minlon maxlat maxlon zoom url [overlay_url ...]

Centered mode (`-c`):

    stitch [options] -c lat lon width height zoom url [overlay_url ...]

  * If `-o outfile` is omitted, PNG output is written to standard output.
  * URLs should include `{z}`, `{x}`, and `{y}` tokens for zoom, x, and y. A `{s}` token is replaced deterministically with `a`, `b`, or `c` based on `(x + y) % 3`. Zoom levels 0 to 32 are accepted.
  * If more than one URL is given, layers are composited on top of each other in command-line order.
  * Use `--` before coordinates so negative latitudes or longitudes are not interpreted as option flags.
  * `-s size` (or `-t size`) sets the tile size in pixels (default 256, up to 8192).

Network options
---------------

  * `--socks5-hostname host:port`: Fetch tiles through a SOCKS5 proxy with remote hostname resolution.
  * `--parallel n`: Concurrent tile downloads (1 to 1024, default 8). Keep this modest for public tile servers.
  * `--retry count`: Additional attempts for transient failures (default 0). Retries apply to transient proxy, DNS, connection, timeout, TLS, send/receive, partial-transfer errors, and HTTP 408, 429, 500, 502, 503, and 504 responses. HTTP 404 is treated as a missing (transparent) tile; other non-2xx HTTP statuses fail immediately.
  * `--retry-delay seconds`: Initial retry delay with exponential backoff (default 1). Download slots are released while a failed tile waits, so other tiles continue downloading.
  * `--cache-dir dir`: Reuse tiles from, and store downloaded tiles in, `dir` using a sharded `<hash>/<z>/<x>/<y>.tile` layout shared across both binaries. Cached tiles are never refreshed; delete the directory to fetch fresh copies.

Each request uses a 15-second connect timeout, a 60-second transfer timeout, and a 64 MiB per-tile size limit.

Processing and output options
-----------------------------

  * `--threads n`: Worker threads for cache I/O, tile decoding, compositing, and PNG/GeoTIFF encoding (1 to 256, default: `min(CPUs, total_tiles)`).
  * `--compress-level n`: Output compression level. PNG accepts 0 to 9 (default 3; 0 writes uncompressed PNG). GeoTIFF applies this to `deflate` (1 to 9) and `zstd` (1 to 22).
  * `--tiff-compression lzw|deflate|zstd|none`: GeoTIFF compression codec (default `lzw`). `zstd` is usually faster and smaller if supported by downstream readers.
  * `--channels auto|rgb|rgba`: Output channel mode (default `auto`). When the full image fits inside the active band window (up to ~4096 px tall), `auto` checks every band and writes 3-channel RGB if opaque or 4-channel RGBA otherwise. For taller multi-window streaming exports, `auto` streams RGBA directly; pass `--channels rgb` if your source tiles are known to be opaque.
  * `-f png|geotiff`: Output format (default `png`). GeoTIFFs use 256x256 internal tiles, horizontal differencing predictor when compressed, EPSG:3857 georeferencing, and automatically switch to BigTIFF when worst-case tiled output could exceed 4 GiB.
  * `-w`: Write a `.pnw` or `.tfw` world file using pixel-center coordinates.

Restrictions
------------

  * GeoTIFF output requires `-o outfile` (cannot be written to stdout).
  * Worldfile generation (`-w`) requires `-o outfile`.

Benchmarks
----------

Measured on a 32-core x86_64 Linux machine using portable release builds (live LINZ rows: median of 5 alternating warm-CDN runs; cached LINZ: median of 9 runs; 10K synthetic JPEG rows: median of 3 runs with `--channels rgb`; 20K row: 1 run with `--channels rgb`):

| Workload | C (`c/stitch`) | Rust (`rust/target/release/stitch`) |
| :--- | ---: | ---: |
| LINZ Aerial 1216x320 z16 (live HTTPS PNG) | 178 ms (28 MB RSS) | 182 ms (17 MB RSS) |
| LINZ Aerial 1200x630 z18 (live HTTPS PNG) | 190 ms (33 MB RSS) | 195 ms (19 MB RSS) |
| LINZ Aerial 1200x630 z18 (cached PNG) | 9.5 ms (29 MB RSS) | 6.4 ms (21 MB RSS) |
| 10K x 10K cached JPEG to PNG (lvl 3, 1,681 tiles) | 0.15 s (92 MB RSS) | 0.16 s (88 MB RSS) |
| 10K x 10K cached JPEG to GeoTIFF LZW | 0.41 s (80 MB RSS) | 0.36 s (71 MB RSS) |
| 10K x 10K cached JPEG to GeoTIFF Deflate | 0.31 s (88 MB RSS) | 0.34 s (82 MB RSS) |
| 10K x 10K cached JPEG to GeoTIFF Zstd | 0.34 s (169 MB RSS) | 0.34 s (164 MB RSS) |
| 20K x 20K cached JPEG to GeoTIFF Zstd (6,561 tiles) | 1.22 s (213 MB RSS) | 1.20 s (206 MB RSS) |

Building
--------

### Rust (`rust/`)

Requires a Rust toolchain (`cargo` / `rustc`):

    cd rust
    cargo build --release

The compiled binary is written to `rust/target/release/stitch`.

To optimize for the build host's CPU (not portable to older CPUs):

    cd rust
    RUSTFLAGS="-C target-cpu=native" cargo build --release

### C (`c/`)

Requires `pkg-config`, `libcurl`, `libjpeg` (>= 8, `libjpeg-turbo` recommended), `libpng` (>= 1.6), `zlib-ng`, `libzstd`, `libtiff`, and `libgeotiff`.

On Ubuntu/Debian:

    sudo apt-get update
    sudo apt-get install git build-essential pkg-config libcurl4-openssl-dev libpng-dev libjpeg-dev libzlib-ng-dev libzstd-dev libtiff-dev libgeotiff-dev
    cd c
    make

Use `make clean && make NATIVE=1` to rebuild optimized for the build machine's CPU. The compiled binary is written to `c/stitch`.
