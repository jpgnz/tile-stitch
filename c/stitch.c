#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <math.h>
#include <errno.h>
#include <limits.h>
#include <time.h>
#include <unistd.h>
#include <getopt.h>
#include <pthread.h>
#include <setjmp.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/mman.h>
#include <curl/curl.h>
#include <jpeglib.h>
#include <png.h>
#include <zlib-ng.h>
#include <libdeflate.h>
#include <zstd.h>
#if __has_include(<geotiff/geotiffio.h>)
#include <geotiff/geotiffio.h>
#include <geotiff/xtiffio.h>
#else
#include <geotiffio.h>
#include <xtiffio.h>
#endif

// World coordinates are fixed point with this many bits, leaving 8 bits of
// sub-tile (256 pixel) precision at the deepest zoom level.
#define WORLD_BITS 40
#define MAX_ZOOM (WORLD_BITS - 8)
#define MAX_TILESIZE 8192
#define MAX_DIMENSION (1 << 24)
#define MAX_TILE_BYTES (64ULL * 1024 * 1024)
#define TIFF_TILE 256
#define BAND_HEIGHT 256

enum outfileformat {
	OUTFMT_PNG,
	OUTFMT_GEOTIFF
};

enum channel_mode {
	CHANNELS_AUTO,
	CHANNELS_RGB,
	CHANNELS_RGBA
};

static void usage(char **argv) {
	fprintf(stderr, "Usage: %s [options] minlat minlon maxlat maxlon zoom http://whatever/{z}/{x}/{y}.png ...\n", argv[0]);
	fprintf(stderr, "Usage: %s [options] -c lat lon width height zoom http://whatever/{z}/{x}/{y}.png ...\n", argv[0]);
	fprintf(stderr, "Options:\n");
	fprintf(stderr, "  -o outfile                   output file (PNG is written to stdout if omitted)\n");
	fprintf(stderr, "  -f png|geotiff               output format (default png)\n");
	fprintf(stderr, "  -w                           also write a world file\n");
	fprintf(stderr, "  -s size, -t size             tile size in pixels (default 256)\n");
	fprintf(stderr, "  --socks5-hostname host:port  fetch tiles through a SOCKS5 proxy\n");
	fprintf(stderr, "  --retry count                retries for transient failures (default 0)\n");
	fprintf(stderr, "  --retry-delay seconds        initial retry delay (default 1)\n");
	fprintf(stderr, "  --parallel n                 concurrent tile downloads (default 8)\n");
	fprintf(stderr, "  --threads n                  worker threads (default: all CPUs, max 256)\n");
	fprintf(stderr, "  --cache-dir dir              reuse tiles from, and store tiles in, dir\n");
	fprintf(stderr, "  --compress-level n           PNG 0-9 (default 3), TIFF deflate 1-9, TIFF zstd 1-22\n");
	fprintf(stderr, "  --tiff-compression type      lzw (default), deflate, zstd, or none\n");
	fprintf(stderr, "  --channels auto|rgb|rgba     output channels (default auto)\n");
}

static void *xmalloc(size_t n) {
	void *p = malloc(n ? n : 1);
	if (p == NULL) {
		fprintf(stderr, "Out of memory (%zu bytes)\n", n);
		exit(EXIT_FAILURE);
	}
	return p;
}

static void *xcalloc(size_t count, size_t size) {
	void *p = calloc(count ? count : 1, size ? size : 1);
	if (p == NULL) {
		fprintf(stderr, "Out of memory\n");
		exit(EXIT_FAILURE);
	}
	return p;
}

static char *xstrdup(const char *s) {
	char *p = strdup(s);
	if (p == NULL) {
		fprintf(stderr, "Out of memory\n");
		exit(EXIT_FAILURE);
	}
	return p;
}

static int retryable_curl_error(CURLcode result) {
	switch (result) {
	case CURLE_COULDNT_RESOLVE_PROXY:
	case CURLE_COULDNT_RESOLVE_HOST:
	case CURLE_COULDNT_CONNECT:
	case CURLE_WEIRD_SERVER_REPLY:
	case CURLE_HTTP2:
	case CURLE_PARTIAL_FILE:
	case CURLE_OPERATION_TIMEDOUT:
	case CURLE_SSL_CONNECT_ERROR:
	case CURLE_GOT_NOTHING:
	case CURLE_SEND_ERROR:
	case CURLE_RECV_ERROR:
	case CURLE_HTTP2_STREAM:
#if LIBCURL_VERSION_NUM >= 0x074900
	case CURLE_PROXY:
#endif
		return 1;
	default:
		return 0;
	}
}

static int retryable_http_status(long status) {
	return status == 408 || status == 429 || status == 500 || status == 502 || status == 503 || status == 504;
}

static unsigned int parse_unsigned_option(const char *name, const char *value) {
	char *end;
	errno = 0;
	unsigned long parsed = strtoul(value, &end, 10);
	if (errno != 0 || value[0] == '\0' || value[0] == '-' || *end != '\0' || parsed > UINT_MAX) {
		fprintf(stderr, "Invalid %s: %s\n", name, value);
		exit(EXIT_FAILURE);
	}
	return (unsigned int) parsed;
}

static unsigned int parse_ranged_option(const char *name, const char *value, unsigned int min, unsigned int max) {
	unsigned int parsed = parse_unsigned_option(name, value);
	if (parsed < min || parsed > max) {
		fprintf(stderr, "Invalid %s: %s (must be %u to %u)\n", name, value, min, max);
		exit(EXIT_FAILURE);
	}
	return parsed;
}

static uint64_t clamp_world(double v, double n) {
	if (!(v >= 0)) {
		return 0;
	}
	if (v >= n) {
		return (uint64_t) n - 1;
	}
	return (uint64_t) v;
}

// http://wiki.openstreetmap.org/wiki/Slippy_map_tilenames
static void latlon2tile(double lat, double lon, int zoom, uint64_t *x, uint64_t *y) {
	double lat_rad = lat * M_PI / 180.0;
	double n = ldexp(1.0, zoom);

	*x = clamp_world(n * ((lon + 180.0) / 360.0), n);
	*y = clamp_world(n * (1.0 - (log(tan(lat_rad) + 1.0 / cos(lat_rad)) / M_PI)) / 2.0, n);
}

static void tile2latlon(uint64_t x, uint64_t y, int zoom, double *lat, double *lon) {
	double n = ldexp(1.0, zoom);
	*lon = 360.0 * x / n - 180.0;
	double m = M_PI * (1.0 - 2.0 * y / n);
	// Avoid libm sinh@GLIBC_2.44 for compatibility with older glibc (e.g. Ubuntu)
	double lat_rad = atan(0.5 * (exp(m) - exp(-m)));
	*lat = lat_rad * 180.0 / M_PI;
}

// Convert lat/lon in WGS84 to XY in Spherical Mercator (EPSG:3857)
static void projectlatlon(double lat, double lon, double *x, double *y) {
	static const double originshift = 20037508.342789244;
	*x = lon * originshift / 180.0;
	*y = log(tan((90.0 + lat) * M_PI / 360.0)) / (M_PI / 180.0);
	*y = *y * originshift / 180.0;
}

static double now_seconds(void) {
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return ts.tv_sec + ts.tv_nsec / 1e9;
}

static inline uint64_t xorshift64(uint64_t *state) {
	uint64_t x = *state;
	x ^= x << 13;
	x ^= x >> 7;
	x ^= x << 17;
	*state = x;
	return x;
}

/* Download buffers, recycled through a pool */

struct buffer {
	unsigned char *buf;
	size_t len;
	size_t cap;
	struct buffer *next;
};

static pthread_mutex_t pool_lock = PTHREAD_MUTEX_INITIALIZER;
static struct buffer *pool_free = NULL;

static struct buffer *pool_get(void) {
	pthread_mutex_lock(&pool_lock);
	struct buffer *b = pool_free;
	if (b != NULL) {
		pool_free = b->next;
	}
	pthread_mutex_unlock(&pool_lock);

	if (b == NULL) {
		b = xcalloc(1, sizeof(struct buffer));
	}
	b->len = 0;
	return b;
}

static void pool_put(struct buffer *b) {
	if (b == NULL) {
		return;
	}
	pthread_mutex_lock(&pool_lock);
	b->next = pool_free;
	pool_free = b;
	pthread_mutex_unlock(&pool_lock);
}

static void pool_drain(void) {
	pthread_mutex_lock(&pool_lock);
	struct buffer *b = pool_free;
	pool_free = NULL;
	pthread_mutex_unlock(&pool_lock);
	while (b != NULL) {
		struct buffer *next = b->next;
		free(b->buf);
		free(b);
		b = next;
	}
}

static int buffer_reserve(struct buffer *b, size_t want) {
	if (want > MAX_TILE_BYTES) {
		return -1;
	}
	if (want <= b->cap) {
		return 0;
	}
	size_t cap = b->cap ? b->cap : 64 * 1024;
	while (cap < want) {
		if (cap > MAX_TILE_BYTES / 2) {
			cap = MAX_TILE_BYTES;
			break;
		}
		cap *= 2;
	}
	unsigned char *p = realloc(b->buf, cap);
	if (p == NULL) {
		return -1;
	}
	b->buf = p;
	b->cap = cap;
	return 0;
}

static size_t curl_receive(char *ptr, size_t size, size_t nmemb, void *v) {
	struct buffer *b = v;
	if (nmemb != 0 && size > SIZE_MAX / nmemb) {
		return 0;
	}
	size_t n = size * nmemb;
	if (n > MAX_TILE_BYTES || b->len > MAX_TILE_BYTES - n) {
		return 0;
	}
	if (buffer_reserve(b, b->len + n) != 0) {
		return 0;
	}
	memcpy(b->buf + b->len, ptr, n);
	b->len += n;
	return n;
}

/* URL templates, parsed once */

enum token {
	TOKEN_LITERAL,
	TOKEN_Z,
	TOKEN_X,
	TOKEN_Y,
	TOKEN_S
};

struct segment {
	enum token token;
	const char *text;
	size_t len;
};

struct url_template {
	const char *source;
	struct segment *segments;
	int nsegments;
	size_t maxlen;
	uint64_t hash;
};

static void template_add(struct url_template *t, enum token token, const char *text, size_t len) {
	t->segments[t->nsegments].token = token;
	t->segments[t->nsegments].text = text;
	t->segments[t->nsegments].len = len;
	t->nsegments++;
	t->maxlen += token == TOKEN_LITERAL ? len : 20;
}

static void template_parse(struct url_template *t, const char *url) {
	t->source = url;
	t->segments = xmalloc((strlen(url) + 1) * sizeof(struct segment));
	t->nsegments = 0;
	t->maxlen = 1;

	const char *literal = url;
	const char *cp = url;
	while (*cp) {
		if (cp[0] == '{' && cp[1] != '\0' && cp[2] == '}') {
			enum token token;
			switch (cp[1]) {
			case 'z':
				token = TOKEN_Z;
				break;
			case 'x':
				token = TOKEN_X;
				break;
			case 'y':
				token = TOKEN_Y;
				break;
			case 's':
				token = TOKEN_S;
				break;
			default:
				fprintf(stderr, "Unknown format token %c\n", cp[1]);
				exit(EXIT_FAILURE);
			}
			if (cp > literal) {
				template_add(t, TOKEN_LITERAL, literal, (size_t) (cp - literal));
			}
			template_add(t, token, NULL, 0);
			cp += 3;
			literal = cp;
		} else {
			cp++;
		}
	}
	if (cp > literal) {
		template_add(t, TOKEN_LITERAL, literal, (size_t) (cp - literal));
	}

	// FNV-1a 64-bit hash, used to key the tile cache
	t->hash = 14695981039346656037ULL;
	for (cp = url; *cp; cp++) {
		t->hash ^= (unsigned char) *cp;
		t->hash *= 1099511628211ULL;
	}
}

static void template_expand(const struct url_template *t, int zoom, unsigned int tx, unsigned int ty, uint64_t *rng, char *out) {
	for (int n = 0; n < t->nsegments; n++) {
		const struct segment *s = &t->segments[n];
		switch (s->token) {
		case TOKEN_LITERAL:
			memcpy(out, s->text, s->len);
			out += s->len;
			break;
		case TOKEN_Z:
			out += sprintf(out, "%d", zoom);
			break;
		case TOKEN_X:
			out += sprintf(out, "%u", tx);
			break;
		case TOKEN_Y:
			out += sprintf(out, "%u", ty);
			break;
		case TOKEN_S:
			*out++ = (char) ('a' + (xorshift64(rng) % 3));
			break;
		}
	}
	*out = '\0';
}

/* Sharded tile cache: <dir>/<hash16>/<z>/<x>/<y>.tile */

static int make_dirs_recursive(const char *dir) {
	if (dir == NULL || dir[0] == '\0') {
		errno = EINVAL;
		return -1;
	}
	char *path = xstrdup(dir);
	for (char *cp = path + 1; *cp; cp++) {
		if (*cp == '/') {
			*cp = '\0';
			mkdir(path, 0777);
			*cp = '/';
		}
	}
	int rc = 0;
	if (mkdir(path, 0777) != 0 && errno != EEXIST) {
		rc = -1;
	} else {
		struct stat st;
		if (stat(path, &st) != 0 || !S_ISDIR(st.st_mode)) {
			errno = ENOTDIR;
			rc = -1;
		}
	}
	free(path);
	return rc;
}

static void cache_path_buf(char *out, size_t outsz, const char *dir, const struct url_template *t, int zoom, unsigned int tx, unsigned int ty) {
	snprintf(out, outsz, "%s/%016llx/%d/%u/%u.tile", dir, (unsigned long long) t->hash, zoom, tx, ty);
}

static int cache_load(const char *path, struct buffer *b) {
	FILE *fp = fopen(path, "rb");
	if (fp == NULL) {
		return 0;
	}
	struct stat st;
	if (fstat(fileno(fp), &st) != 0 || st.st_size <= 0 || (uint64_t) st.st_size > MAX_TILE_BYTES || buffer_reserve(b, (size_t) st.st_size) != 0) {
		fclose(fp);
		return 0;
	}
	size_t n = fread(b->buf, 1, (size_t) st.st_size, fp);
	fclose(fp);
	if (n != (size_t) st.st_size) {
		return 0;
	}
	b->len = n;
	return 1;
}

static void cache_store(const char *path, int worker_id, const unsigned char *data, size_t len) {
	// Ensure parent sharded directory exists (fast path: fopen succeeds directly if dir exists)
	size_t tmplen = strlen(path) + 48;
	char *tmp = xmalloc(tmplen);
	snprintf(tmp, tmplen, "%s.%ld.%d.tmp", path, (long) getpid(), worker_id);

	FILE *fp = fopen(tmp, "wb");
	if (fp == NULL && errno == ENOENT) {
		char *parent = xstrdup(path);
		char *slash = strrchr(parent, '/');
		if (slash != NULL && slash != parent) {
			*slash = '\0';
			make_dirs_recursive(parent);
		}
		free(parent);
		fp = fopen(tmp, "wb");
	}

	int ok = 0;
	if (fp != NULL) {
		ok = fwrite(data, 1, len, fp) == len;
		ok = (fclose(fp) == 0) && ok;
		ok = ok && rename(tmp, path) == 0;
	}
	if (!ok) {
		fprintf(stderr, "Can't write cache file %s: %s\n", path, strerror(errno));
		unlink(tmp);
	}
	free(tmp);
}

/* Precomputed bit-exact 24-bit reciprocal LUT for straight-alpha compositing */

static uint32_t alpha_recip[256];

static void init_alpha_recip(void) {
	alpha_recip[0] = 0;
	for (unsigned int a = 1; a <= 255; a++) {
		alpha_recip[a] = ((1U << 24) + a - 1) / a;
	}
}

static inline unsigned int div255(unsigned int x) {
	x += 128;
	return (x + (x >> 8)) >> 8;
}

/* Sliding-window output bands */

struct band {
	unsigned char *buf;    // RGBA pixels: width * rows * 4
	int index;             // global band index (0 .. nbands - 1)
	int y_start;           // first output row covered by this band
	int rows;              // number of output rows in this band (<= BAND_HEIGHT)
	atomic_int remaining;  // remaining (tx, ty, layer) tile completions overlapping this band
	atomic_int has_alpha;  // 1 if any pixel in layer 0 was missing or had alpha < 255
	atomic_int multi_layer_touched; // 1 if layer > 0 composited over a band that had alpha
};

/* Forward declarations */
struct pipeline;
struct worker;

/* Parallel PNG streaming encoder using zlib-ng */

struct png_chunk_result {
	unsigned char *idat_frame; // [4 len]["IDAT"][payload][4 crc]
	size_t frame_len;
	uint32_t adler;
	size_t uncomp_len;
};

struct png_writer {
	FILE *fp;
	const char *outfile;
	int width;
	int height;
	int spp;
	int level;
	uint32_t running_adler;
	int rows_written;
	int started;
};

static inline void put_be32(unsigned char *p, uint32_t v) {
	p[0] = (unsigned char) (v >> 24);
	p[1] = (unsigned char) (v >> 16);
	p[2] = (unsigned char) (v >> 8);
	p[3] = (unsigned char) v;
}

static int png_write_raw_chunk(FILE *fp, const char type[4], const unsigned char *data, size_t len) {
	unsigned char hdr[8];
	put_be32(hdr, (uint32_t) len);
	memcpy(hdr + 4, type, 4);
	uint32_t crc = zng_crc32_z(0, hdr + 4, 4);
	if (len > 0) {
		crc = zng_crc32_z(crc, data, len);
	}
	unsigned char crc_be[4];
	put_be32(crc_be, crc);
	if (fwrite(hdr, 1, 8, fp) != 8) {
		return -1;
	}
	if (len > 0 && fwrite(data, 1, len, fp) != len) {
		return -1;
	}
	if (fwrite(crc_be, 1, 4, fp) != 4) {
		return -1;
	}
	return 0;
}

static int png_writer_start(struct png_writer *pw, const char *outfile, int width, int height, int spp, int level) {
	memset(pw, 0, sizeof(*pw));
	pw->outfile = outfile;
	pw->width = width;
	pw->height = height;
	pw->spp = spp;
	pw->level = level;
	pw->running_adler = 1;
	pw->rows_written = 0;

	if (outfile != NULL) {
		pw->fp = fopen(outfile, "wb");
		if (pw->fp == NULL) {
			perror(outfile);
			return -1;
		}
	} else {
		pw->fp = stdout;
	}

	static const unsigned char sig[8] = {137, 80, 78, 71, 13, 10, 26, 10};
	if (fwrite(sig, 1, 8, pw->fp) != 8) {
		return -1;
	}

	unsigned char ihdr[13];
	put_be32(ihdr + 0, (uint32_t) width);
	put_be32(ihdr + 4, (uint32_t) height);
	ihdr[8] = 8;                           // bit depth
	ihdr[9] = (spp == 3) ? 2 : 6;          // RGB or RGBA
	ihdr[10] = 0;                          // deflate
	ihdr[11] = 0;                          // adaptive filter
	ihdr[12] = 0;                          // non-interlaced
	if (png_write_raw_chunk(pw->fp, "IHDR", ihdr, 13) != 0) {
		return -1;
	}

	// Write 2-byte zlib header in its own small IDAT chunk
	unsigned char zhdr[2] = {0x78, 0x01};
	if (png_write_raw_chunk(pw->fp, "IDAT", zhdr, 2) != 0) {
		return -1;
	}

	pw->started = 1;
	return 0;
}

// Filter a strip of rows from RGBA band buffer into PNG scanlines (filter byte + RGB/RGBA)
static void png_filter_strip(const unsigned char *rgba, int width, int nrows, int spp, int use_sub, unsigned char *out) {
	const size_t raw_row = (size_t) width * (size_t) spp;
	const size_t filt_row = raw_row + 1;
	const unsigned char ftype = use_sub ? 1 : 0;

	for (int r = 0; r < nrows; r++) {
		const unsigned char *src = rgba + (size_t) r * (size_t) width * 4;
		unsigned char *dst = out + (size_t) r * filt_row;
		dst[0] = ftype;
		unsigned char *p = dst + 1;

		if (!use_sub) {
			if (spp == 4) {
				memcpy(p, src, raw_row);
			} else {
				for (int x = 0; x < width; x++, src += 4, p += 3) {
					p[0] = src[0];
					p[1] = src[1];
					p[2] = src[2];
				}
			}
		} else {
			if (spp == 4) {
				p[0] = src[0];
				p[1] = src[1];
				p[2] = src[2];
				p[3] = src[3];
				for (int x = 1; x < width; x++) {
					const unsigned char *cur = src + (size_t) x * 4;
					const unsigned char *prv = cur - 4;
					unsigned char *d = p + (size_t) x * 4;
					d[0] = (unsigned char) (cur[0] - prv[0]);
					d[1] = (unsigned char) (cur[1] - prv[1]);
					d[2] = (unsigned char) (cur[2] - prv[2]);
					d[3] = (unsigned char) (cur[3] - prv[3]);
				}
			} else {
				p[0] = src[0];
				p[1] = src[1];
				p[2] = src[2];
				for (int x = 1; x < width; x++) {
					const unsigned char *cur = src + (size_t) x * 4;
					const unsigned char *prv = cur - 4;
					unsigned char *d = p + (size_t) x * 3;
					d[0] = (unsigned char) (cur[0] - prv[0]);
					d[1] = (unsigned char) (cur[1] - prv[1]);
					d[2] = (unsigned char) (cur[2] - prv[2]);
				}
			}
		}
	}
}

// Compress filtered PNG scanlines into a complete pre-framed IDAT chunk (raw deflate + Z_SYNC_FLUSH)
static void png_compress_strip(const unsigned char *filtered, size_t flen, int level, struct png_chunk_result *res) {
	res->uncomp_len = flen;
	res->adler = zng_adler32_z(1, filtered, flen);

	if (level == 0) {
		// Uncompressed RFC 1951 non-final stored blocks (max 65535 bytes each)
		size_t nblocks = (flen + 65534) / 65535;
		if (nblocks == 0) nblocks = 1;
		size_t payload_len = flen + nblocks * 5;
		unsigned char *frame = xmalloc(payload_len + 12);
		put_be32(frame, (uint32_t) payload_len);
		memcpy(frame + 4, "IDAT", 4);

		unsigned char *dst = frame + 8;
		size_t pos = 0;
		while (pos < flen) {
			size_t chunk = flen - pos;
			if (chunk > 65535) chunk = 65535;
			uint16_t len16 = (uint16_t) chunk;
			uint16_t nlen16 = (uint16_t) ~len16;
			*dst++ = 0x00; // BFINAL=0, BTYPE=00 (stored)
			*dst++ = (unsigned char) (len16 & 0xFF);
			*dst++ = (unsigned char) (len16 >> 8);
			*dst++ = (unsigned char) (nlen16 & 0xFF);
			*dst++ = (unsigned char) (nlen16 >> 8);
			memcpy(dst, filtered + pos, chunk);
			dst += chunk;
			pos += chunk;
		}
		uint32_t crc = zng_crc32_z(0, frame + 4, payload_len + 4);
		put_be32(frame + 8 + payload_len, crc);
		res->idat_frame = frame;
		res->frame_len = payload_len + 12;
		return;
	}

	zng_stream strm;
	memset(&strm, 0, sizeof(strm));
	if (zng_deflateInit2(&strm, level, Z_DEFLATED, -15, 8, Z_DEFAULT_STRATEGY) != Z_OK) {
		fprintf(stderr, "zlib-ng deflateInit2 failed\n");
		exit(EXIT_FAILURE);
	}

	size_t cap = flen + (flen >> 3) + 1024;
	unsigned char *frame = xmalloc(cap + 12);
	memcpy(frame + 4, "IDAT", 4);

	strm.next_in = (unsigned char *) filtered;
	strm.avail_in = (uint32_t) flen;
	size_t out_pos = 0;

	// Handle inputs > 4 GiB safely in chunks if ever needed (strips are a few MB)
	while (1) {
		if (out_pos == cap) {
			cap *= 2;
			unsigned char *nframe = realloc(frame, cap + 12);
			if (nframe == NULL) {
				fprintf(stderr, "Out of memory\n");
				exit(EXIT_FAILURE);
			}
			frame = nframe;
		}
		strm.next_out = frame + 8 + out_pos;
		size_t avail = cap - out_pos;
		strm.avail_out = avail > UINT32_MAX ? UINT32_MAX : (uint32_t) avail;
		int rc = zng_deflate(&strm, Z_SYNC_FLUSH);
		if (rc != Z_OK && rc != Z_BUF_ERROR) {
			fprintf(stderr, "zlib-ng deflate failed: %d\n", rc);
			exit(EXIT_FAILURE);
		}
		out_pos = (size_t) (strm.next_out - (frame + 8));
		if (strm.avail_in == 0 && strm.avail_out > 0) {
			break;
		}
	}

	zng_deflateEnd(&strm);

	put_be32(frame, (uint32_t) out_pos);
	uint32_t crc = zng_crc32_z(0, frame + 4, out_pos + 4);
	put_be32(frame + 8 + out_pos, crc);
	res->idat_frame = frame;
	res->frame_len = out_pos + 12;
}

static int png_writer_finish(struct png_writer *pw, int patch_height) {
	// Final empty DEFLATE block (BFINAL=1, stored len=0) + 4-byte BE Adler-32
	unsigned char tail[9];
	tail[0] = 0x01;
	tail[1] = 0x00;
	tail[2] = 0x00;
	tail[3] = 0xFF;
	tail[4] = 0xFF;
	put_be32(tail + 5, pw->running_adler);

	if (png_write_raw_chunk(pw->fp, "IDAT", tail, 9) != 0) {
		return -1;
	}
	if (png_write_raw_chunk(pw->fp, "IEND", NULL, 0) != 0) {
		return -1;
	}

	if (patch_height > 0 && pw->outfile != NULL) {
		// Patch IHDR height & CRC so partial RGB file is a valid PNG for RGBA upgrade
		unsigned char ihdr[17];
		memcpy(ihdr, "IHDR", 4);
		put_be32(ihdr + 4, (uint32_t) pw->width);
		put_be32(ihdr + 8, (uint32_t) patch_height);
		ihdr[12] = 8;
		ihdr[13] = (pw->spp == 3) ? 2 : 6;
		ihdr[14] = 0;
		ihdr[15] = 0;
		ihdr[16] = 0;
		uint32_t crc = zng_crc32_z(0, ihdr, 17);
		unsigned char patch[13];
		put_be32(patch, (uint32_t) patch_height);
		memcpy(patch + 4, ihdr + 12, 5);
		put_be32(patch + 9, crc);
		if (fseek(pw->fp, 20, SEEK_SET) != 0 || fwrite(patch, 1, 13, pw->fp) != 13) {
			return -1;
		}
	}

	if (pw->outfile != NULL) {
		if (fclose(pw->fp) != 0) {
			perror(pw->outfile);
			pw->fp = NULL;
			return -1;
		}
		pw->fp = NULL;
	} else {
		fflush(pw->fp);
	}
	return 0;
}

/* Fast hash-table TIFF 6.0 LZW encoder (MSB-first, early change) */

struct lzw_state {
	uint32_t keys[8192];   // (gen << 20) | (prefix << 8) | byte
	uint16_t codes[8192];
	uint32_t gen;
};

static size_t tiff_lzw_compress(struct lzw_state *st, const unsigned char *src, size_t len, unsigned char *out) {
	size_t opos = 0;
	uint64_t bitbuf = 0;
	int nbits = 0;

#define LZW_EMIT(code, width) do {                                   \
	bitbuf = (bitbuf << (width)) | (uint64_t) (code);            \
	nbits += (width);                                            \
	while (nbits >= 8) {                                         \
		nbits -= 8;                                          \
		out[opos++] = (unsigned char) (bitbuf >> nbits);     \
	}                                                            \
} while (0)

#define LZW_RESET_TABLE() do {                                       \
	st->gen = (st->gen + 1) & 0xFFF;                             \
	if (st->gen == 0) {                                          \
		memset(st->keys, 0, sizeof(st->keys));               \
		st->gen = 1;                                         \
	}                                                            \
} while (0)

	int bits = 9;
	unsigned int next_code = 258;
	LZW_RESET_TABLE();
	LZW_EMIT(256, 9); // CLEAR

	if (len == 0) {
		LZW_EMIT(257, 9); // EOI
		if (nbits > 0) {
			out[opos++] = (unsigned char) (bitbuf << (8 - nbits));
		}
		return opos;
	}

	unsigned int prefix = src[0];
	uint32_t gen_shifted = st->gen << 20;

	for (size_t i = 1; i < len; i++) {
		unsigned int c = src[i];
		uint32_t key = gen_shifted | (prefix << 8) | c;
		uint32_t slot = ((prefix << 5) ^ c ^ (prefix >> 3)) & 8191;

		int found = 0;
		while (1) {
			uint32_t k = st->keys[slot];
			if (k == key) {
				prefix = st->codes[slot];
				found = 1;
				break;
			}
			if ((k >> 20) != st->gen) {
				break;
			}
			slot = (slot + 1) & 8191;
		}
		if (found) {
			continue;
		}

		LZW_EMIT(prefix, bits);
		st->keys[slot] = key;
		st->codes[slot] = (uint16_t) next_code;
		next_code++;

		if (next_code == 512) {
			bits = 10;
		} else if (next_code == 1024) {
			bits = 11;
		} else if (next_code == 2048) {
			bits = 12;
		} else if (next_code == 4094) {
			LZW_EMIT(256, 12);
			next_code = 258;
			bits = 9;
			LZW_RESET_TABLE();
			gen_shifted = st->gen << 20;
		}
		prefix = c;
	}

	LZW_EMIT(prefix, bits);
	LZW_EMIT(257, bits); // EOI
	if (nbits > 0) {
		out[opos++] = (unsigned char) (bitbuf << (8 - nbits));
	}

#undef LZW_EMIT
#undef LZW_RESET_TABLE
	return opos;
}

/* Parallel GeoTIFF writer */

struct tiff_tile_result {
	unsigned char *comp;
	size_t comp_len;
	uint32_t tile_id;
};

struct tiff_writer {
	TIFF *tif;
	GTIF *gtif;
	const char *outfile;
	int width;
	int height;
	int spp;
	int compression;
	int level;
	double px, py, minx, maxy;
	int started;
	int bands_written;
};

static int tiff_writer_start(struct tiff_writer *tw, const char *outfile, int width, int height, int spp, int compression, int level, double px, double py, double minx, double maxy) {
	memset(tw, 0, sizeof(*tw));
	tw->outfile = outfile;
	tw->width = width;
	tw->height = height;
	tw->spp = spp;
	tw->compression = compression;
	tw->level = level;
	tw->px = px;
	tw->py = py;
	tw->minx = minx;
	tw->maxy = maxy;

	int bigtiff = (uint64_t) width * (uint64_t) height * (uint64_t) spp >= 4000000000ULL;
	tw->tif = XTIFFOpen(outfile, bigtiff ? "w8" : "w");
	if (!tw->tif) {
		fprintf(stderr, "TIF failure (open %s)\n", outfile);
		return -1;
	}
	tw->gtif = GTIFNew(tw->tif);
	if (!tw->gtif) {
		fprintf(stderr, "GTIFF failure (geotiff struct)\n");
		XTIFFClose(tw->tif);
		tw->tif = NULL;
		return -1;
	}

	double pixscale[3] = {px, py, 0.0};
	double tiepoints[6] = {0.0, 0.0, 0.0, minx, maxy, 0.0};
	TIFFSetField(tw->tif, TIFFTAG_GEOPIXELSCALE, 3, pixscale);
	TIFFSetField(tw->tif, TIFFTAG_GEOTIEPOINTS, 6, tiepoints);

	TIFFSetField(tw->tif, TIFFTAG_IMAGEWIDTH, (uint32_t) width);
	TIFFSetField(tw->tif, TIFFTAG_IMAGELENGTH, (uint32_t) height);
	TIFFSetField(tw->tif, TIFFTAG_BITSPERSAMPLE, 8);
	TIFFSetField(tw->tif, TIFFTAG_SAMPLESPERPIXEL, spp);
	TIFFSetField(tw->tif, TIFFTAG_PLANARCONFIG, PLANARCONFIG_CONTIG);
	TIFFSetField(tw->tif, TIFFTAG_PHOTOMETRIC, PHOTOMETRIC_RGB);
	TIFFSetField(tw->tif, TIFFTAG_TILEWIDTH, (uint32_t) TIFF_TILE);
	TIFFSetField(tw->tif, TIFFTAG_TILELENGTH, (uint32_t) TIFF_TILE);
	if (!TIFFSetField(tw->tif, TIFFTAG_COMPRESSION, compression)) {
		fprintf(stderr, "TIFF compression not supported\n");
		return -1;
	}
	if (compression != COMPRESSION_NONE) {
		TIFFSetField(tw->tif, TIFFTAG_PREDICTOR, 2);
	}
	if (level >= 0 && compression == COMPRESSION_ADOBE_DEFLATE) {
		TIFFSetField(tw->tif, TIFFTAG_ZIPQUALITY, level);
	}
#ifdef COMPRESSION_ZSTD
	if (level >= 0 && compression == COMPRESSION_ZSTD) {
		TIFFSetField(tw->tif, TIFFTAG_ZSTD_LEVEL, level);
	}
#endif
	if (spp == 4) {
		uint16_t extra = EXTRASAMPLE_UNASSALPHA;
		TIFFSetField(tw->tif, TIFFTAG_EXTRASAMPLES, 1, &extra);
	}

	GTIFKeySet(tw->gtif, GTModelTypeGeoKey, TYPE_SHORT, 1, ModelTypeProjected);
	GTIFKeySet(tw->gtif, GTRasterTypeGeoKey, TYPE_SHORT, 1, RasterPixelIsArea);
	GTIFKeySet(tw->gtif, GTCitationGeoKey, TYPE_ASCII, 0, "WGS 84 / Pseudo-Mercator");
	GTIFKeySet(tw->gtif, GeogCitationGeoKey, TYPE_ASCII, 0, "WGS 84");
	GTIFKeySet(tw->gtif, GeogAngularUnitsGeoKey, TYPE_SHORT, 1, Angular_Degree);
	GTIFKeySet(tw->gtif, GeogLinearUnitsGeoKey, TYPE_SHORT, 1, Linear_Meter);
	GTIFKeySet(tw->gtif, ProjectedCSTypeGeoKey, TYPE_SHORT, 1, 3857);
	GTIFWriteKeys(tw->gtif);

	tw->started = 1;
	return 0;
}

static void tiff_writer_close(struct tiff_writer *tw) {
	if (tw->gtif) {
		GTIFFree(tw->gtif);
		tw->gtif = NULL;
	}
	if (tw->tif) {
		XTIFFClose(tw->tif);
		tw->tif = NULL;
	}
}

static void tiff_compress_tile(
	const unsigned char *band_rgba, int width, int band_rows, int tx_px, int spp,
	int compression, int level,
	struct libdeflate_compressor *deflate_comp, ZSTD_CCtx *zstd_ctx, struct lzw_state *lzw,
	unsigned char *raw_tb, struct tiff_tile_result *res)
{
	const size_t tilebytes = (size_t) TIFF_TILE * TIFF_TILE * (size_t) spp;
	const size_t rowbytes = (size_t) TIFF_TILE * (size_t) spp;
	const int cols = width - tx_px < TIFF_TILE ? width - tx_px : TIFF_TILE;
	const int nrows = band_rows < TIFF_TILE ? band_rows : TIFF_TILE;

	if (cols < TIFF_TILE || nrows < TIFF_TILE) {
		memset(raw_tb, 0, tilebytes);
	}

	for (int r = 0; r < nrows; r++) {
		const unsigned char *src = band_rgba + ((size_t) r * (size_t) width + (size_t) tx_px) * 4;
		unsigned char *dst = raw_tb + (size_t) r * rowbytes;
		if (spp == 4) {
			memcpy(dst, src, (size_t) cols * 4);
		} else {
			for (int i = 0; i < cols; i++, src += 4, dst += 3) {
				dst[0] = src[0];
				dst[1] = src[1];
				dst[2] = src[2];
			}
		}
	}

	if (compression == COMPRESSION_NONE) {
		res->comp = xmalloc(tilebytes);
		memcpy(res->comp, raw_tb, tilebytes);
		res->comp_len = tilebytes;
		return;
	}

	// Horizontal differencing predictor (TIFF PREDICTOR=2)
	for (int r = 0; r < TIFF_TILE; r++) {
		unsigned char *row = raw_tb + (size_t) r * rowbytes;
		for (int i = (int) rowbytes - 1; i >= spp; i--) {
			row[i] = (unsigned char) (row[i] - row[i - spp]);
		}
	}

	if (compression == COMPRESSION_ADOBE_DEFLATE) {
		size_t bound = libdeflate_zlib_compress_bound(deflate_comp, tilebytes);
		res->comp = xmalloc(bound);
		res->comp_len = libdeflate_zlib_compress(deflate_comp, raw_tb, tilebytes, res->comp, bound);
	} else if (compression == COMPRESSION_ZSTD) {
		int zlvl = level >= 1 ? level : 9;
		size_t bound = ZSTD_compressBound(tilebytes);
		res->comp = xmalloc(bound);
		size_t rc = ZSTD_compressCCtx(zstd_ctx, res->comp, bound, raw_tb, tilebytes, zlvl);
		if (ZSTD_isError(rc)) {
			fprintf(stderr, "ZSTD compress error: %s\n", ZSTD_getErrorName(rc));
			exit(EXIT_FAILURE);
		}
		res->comp_len = rc;
	} else {
		// COMPRESSION_LZW
		size_t bound = tilebytes * 2 + 1024;
		res->comp = xmalloc(bound);
		res->comp_len = tiff_lzw_compress(lzw, raw_tb, tilebytes, res->comp);
	}
}

/* Priority Work Queue (Encode tasks preempt Decode/Cache tasks) */

enum task_kind {
	TASK_CACHE_CHECK,
	TASK_DECODE,
	TASK_ENCODE_PNG_STRIP,
	TASK_ENCODE_TIFF_TILE
};

struct encode_job {
	pthread_mutex_t lock;
	pthread_cond_t done_cond;
	int remaining;
	const unsigned char *band_rgba;
	int width;
	int band_rows;
	int spp;
	int compression;
	int level;
	struct png_chunk_result *png_results;
	struct tiff_tile_result *tiff_results;
};

struct task {
	enum task_kind kind;
	// For TASK_CACHE_CHECK / TASK_DECODE:
	struct buffer *data;
	unsigned int tx;
	unsigned int ty;
	int layer;
	char *url;
	char *cache_path; // non-NULL if should write to cache (TASK_DECODE) or read from cache (TASK_CACHE_CHECK)
	// For TASK_ENCODE_*:
	struct encode_job *enc;
	int part_idx;
	int row_start;
	int row_count;
	int tx_px;
	uint32_t tile_id;
};

struct task_ring {
	struct task *items;
	size_t cap;
	size_t head;
	size_t count;
};

static void ring_init(struct task_ring *r, size_t cap) {
	r->items = xmalloc(cap * sizeof(struct task));
	r->cap = cap;
	r->head = 0;
	r->count = 0;
}

static void ring_push(struct task_ring *r, struct task t) {
	if (r->count == r->cap) {
		size_t new_cap = r->cap * 2;
		struct task *ni = xmalloc(new_cap * sizeof(struct task));
		size_t first = r->cap - r->head;
		if (first > r->count) first = r->count;
		memcpy(ni, r->items + r->head, first * sizeof(struct task));
		if (r->count > first) {
			memcpy(ni + first, r->items, (r->count - first) * sizeof(struct task));
		}
		free(r->items);
		r->items = ni;
		r->cap = new_cap;
		r->head = 0;
	}
	r->items[(r->head + r->count) % r->cap] = t;
	r->count++;
}

static struct task ring_pop(struct task_ring *r) {
	struct task t = r->items[r->head];
	r->head = (r->head + 1) % r->cap;
	r->count--;
	return t;
}

struct work_queue {
	pthread_mutex_t lock;
	pthread_cond_t not_empty;
	struct task_ring hi; // encode tasks (preempt decode)
	struct task_ring lo; // cache/decode tasks
	int shutdown;
	atomic_int pending_lo;
};

static void wq_init(struct work_queue *q, size_t cap) {
	pthread_mutex_init(&q->lock, NULL);
	pthread_cond_init(&q->not_empty, NULL);
	ring_init(&q->hi, 64);
	ring_init(&q->lo, cap < 64 ? 64 : cap);
	q->shutdown = 0;
	atomic_init(&q->pending_lo, 0);
}

static void wq_destroy(struct work_queue *q) {
	free(q->hi.items);
	free(q->lo.items);
	pthread_mutex_destroy(&q->lock);
	pthread_cond_destroy(&q->not_empty);
}

static void wq_push_lo(struct work_queue *q, struct task t) {
	pthread_mutex_lock(&q->lock);
	ring_push(&q->lo, t);
	atomic_fetch_add_explicit(&q->pending_lo, 1, memory_order_relaxed);
	pthread_cond_signal(&q->not_empty);
	pthread_mutex_unlock(&q->lock);
}

static void wq_push_hi_batch(struct work_queue *q, const struct task *tasks, int n) {
	pthread_mutex_lock(&q->lock);
	for (int i = 0; i < n; i++) {
		ring_push(&q->hi, tasks[i]);
	}
	pthread_cond_broadcast(&q->not_empty);
	pthread_mutex_unlock(&q->lock);
}

static int wq_pop(struct work_queue *q, struct task *out) {
	pthread_mutex_lock(&q->lock);
	while (q->hi.count == 0 && q->lo.count == 0 && !q->shutdown) {
		pthread_cond_wait(&q->not_empty, &q->lock);
	}
	if (q->hi.count > 0) {
		*out = ring_pop(&q->hi);
		pthread_mutex_unlock(&q->lock);
		return 1;
	}
	if (q->lo.count > 0) {
		*out = ring_pop(&q->lo);
		pthread_mutex_unlock(&q->lock);
		return 1;
	}
	pthread_mutex_unlock(&q->lock);
	return 0;
}

static void wq_shutdown(struct work_queue *q) {
	pthread_mutex_lock(&q->lock);
	q->shutdown = 1;
	pthread_cond_broadcast(&q->not_empty);
	pthread_mutex_unlock(&q->lock);
}

/* Fetch request queue (workers -> main curl thread for cache misses & next layer) */

struct fetch_req {
	unsigned int tx;
	unsigned int ty;
	int layer;
	int skip_cache;
};

struct fetch_req_queue {
	pthread_mutex_t lock;
	struct fetch_req *items;
	size_t cap;
	size_t head;
	size_t count;
};

static void frq_init(struct fetch_req_queue *q, size_t cap) {
	pthread_mutex_init(&q->lock, NULL);
	q->items = xmalloc(cap * sizeof(struct fetch_req));
	q->cap = cap;
	q->head = 0;
	q->count = 0;
}

static void frq_destroy(struct fetch_req_queue *q) {
	free(q->items);
	pthread_mutex_destroy(&q->lock);
}

static void frq_push(struct fetch_req_queue *q, struct fetch_req r, CURLM *multi) {
	pthread_mutex_lock(&q->lock);
	if (q->count == q->cap) {
		size_t ncap = q->cap * 2;
		struct fetch_req *ni = xmalloc(ncap * sizeof(struct fetch_req));
		size_t first = q->cap - q->head;
		if (first > q->count) first = q->count;
		memcpy(ni, q->items + q->head, first * sizeof(struct fetch_req));
		if (q->count > first) {
			memcpy(ni + first, q->items, (q->count - first) * sizeof(struct fetch_req));
		}
		free(q->items);
		q->items = ni;
		q->cap = ncap;
		q->head = 0;
	}
	q->items[(q->head + q->count) % q->cap] = r;
	q->count++;
	pthread_mutex_unlock(&q->lock);
	if (multi != NULL) {
		curl_multi_wakeup(multi);
	}
}

static int frq_pop(struct fetch_req_queue *q, struct fetch_req *out) {
	pthread_mutex_lock(&q->lock);
	if (q->count == 0) {
		pthread_mutex_unlock(&q->lock);
		return 0;
	}
	*out = q->items[q->head];
	q->head = (q->head + 1) % q->cap;
	q->count--;
	pthread_mutex_unlock(&q->lock);
	return 1;
}

/* Main pipeline state */

struct pipeline {
	int width;
	int height;
	int tilesize;
	int zoom;
	unsigned int tx1;
	unsigned int ty1;
	unsigned int ntx;
	unsigned int nty;
	int xa;
	int ya;
	int nurls;
	struct url_template *templates;
	size_t maxurl;
	const char *cache_dir;

	int outfmt;
	const char *outfile;
	int compress_level;
	int tiff_compression;
	int channel_mode;
	double px, py, minx, maxy;

	int threads;
	int nbands;
	int window_size;
	struct band *bands; // ring of window_size bands
	pthread_mutex_t band_lock;
	pthread_cond_t band_ready_cond;
	int next_write_band;   // oldest band not yet written
	int window_tail_band;  // next band index to be initialized when slot frees (== next_write_band + window_size)

	struct work_queue wq;
	struct fetch_req_queue frq;
	CURLM *multi;

	// Progress & error state
	atomic_llong done_tiles;
	long long total_tiles;
	double last_progress_time;
	pthread_mutex_t log_lock;

	atomic_int fatal_error;
	char fatal_msg[512];
	pthread_mutex_t err_lock;

	// Output writers (owned by writer thread)
	struct png_writer pngw;
	struct tiff_writer tiffw;
	int final_spp;
};

static void pipeline_set_error(struct pipeline *p, const char *msg) {
	pthread_mutex_lock(&p->err_lock);
	if (!atomic_load(&p->fatal_error)) {
		snprintf(p->fatal_msg, sizeof(p->fatal_msg), "%s", msg);
		atomic_store(&p->fatal_error, 1);
	}
	pthread_mutex_unlock(&p->err_lock);

	pthread_mutex_lock(&p->band_lock);
	pthread_cond_broadcast(&p->band_ready_cond);
	pthread_mutex_unlock(&p->band_lock);
	if (p->multi != NULL) {
		curl_multi_wakeup(p->multi);
	}
}

static void pipeline_report_progress(struct pipeline *p, const char *url, const char *note) {
	long long done = atomic_fetch_add(&p->done_tiles, 1) + 1;
	double now = now_seconds();
	int is_last = (done >= p->total_tiles);

	pthread_mutex_lock(&p->log_lock);
	if (is_last || now - p->last_progress_time >= 0.1) {
		p->last_progress_time = now;
		fprintf(stderr, "%0.2f%%: %s%s\n", 100.0 * (double) done / (double) p->total_tiles, url, note);
	}
	pthread_mutex_unlock(&p->log_lock);
}

static int band_overlapping_tile_count(const struct pipeline *p, int band_idx) {
	int y_start = band_idx * BAND_HEIGHT;
	int y_end = y_start + BAND_HEIGHT;
	if (y_end > p->height) y_end = p->height;
	int ty_first_off = (y_start + p->ya) / p->tilesize;
	int ty_last_off = (y_end - 1 + p->ya) / p->tilesize;
	if (ty_first_off < 0) ty_first_off = 0;
	if ((unsigned int) ty_last_off >= p->nty) ty_last_off = (int) p->nty - 1;
	int nrows_tiles = ty_last_off - ty_first_off + 1;
	if (nrows_tiles < 0) nrows_tiles = 0;
	return (int) p->ntx * nrows_tiles * p->nurls;
}

static void band_prepare(struct pipeline *p, struct band *b, int band_idx) {
	b->index = band_idx;
	b->y_start = band_idx * BAND_HEIGHT;
	int rows = p->height - b->y_start;
	if (rows > BAND_HEIGHT) rows = BAND_HEIGHT;
	b->rows = rows;
	atomic_store(&b->remaining, band_overlapping_tile_count(p, band_idx));
	atomic_store(&b->has_alpha, 0);
	atomic_store(&b->multi_layer_touched, 0);
	memset(b->buf, 0, (size_t) p->width * (size_t) rows * 4);
}

static void tile_band_range(const struct pipeline *p, unsigned int ty, int *b_first, int *b_last) {
	int yoff = (int) ((long long) (ty - p->ty1) * p->tilesize - p->ya);
	int y0 = yoff < 0 ? 0 : yoff;
	int y1 = yoff + p->tilesize;
	if (y1 > p->height) y1 = p->height;
	if (y0 >= y1) {
		*b_first = 0;
		*b_last = -1;
		return;
	}
	*b_first = y0 / BAND_HEIGHT;
	*b_last = (y1 - 1) / BAND_HEIGHT;
}

/* Compositing into one or more bands */

static void composite_into_bands(struct pipeline *p, const unsigned char *tile, int xoff, int yoff, int layer, int tile_has_alpha) {
	const int ts = p->tilesize;
	const int width = p->width;
	const int height = p->height;

	const int x0 = xoff < 0 ? -xoff : 0;
	const int x1 = width - xoff < ts ? width - xoff : ts;
	const int y0_all = yoff < 0 ? -yoff : 0;
	const int y1_all = height - yoff < ts ? height - yoff : ts;
	if (x0 >= x1 || y0_all >= y1_all) {
		return;
	}

	const int out_y0 = y0_all + yoff;
	const int out_y1 = y1_all + yoff;
	const int b0 = out_y0 / BAND_HEIGHT;
	const int b1 = (out_y1 - 1) / BAND_HEIGHT;
	const size_t copy_bytes = (size_t) (x1 - x0) * 4;

	for (int bi = b0; bi <= b1; bi++) {
		struct band *band = &p->bands[bi % p->window_size];
		unsigned char * const dst_base = band->buf;
		const int by_start = band->y_start;
		const int by_end = by_start + band->rows;

		const int seg_y0 = out_y0 > by_start ? out_y0 : by_start;
		const int seg_y1 = out_y1 < by_end ? out_y1 : by_end;

		if (layer == 0) {
			int found_alpha = 0;
			for (int oy = seg_y0; oy < seg_y1; oy++) {
				const int sy = oy - yoff;
				const unsigned char *s = tile + ((size_t) sy * (size_t) ts + (size_t) x0) * 4;
				unsigned char *d = dst_base + ((size_t) (oy - by_start) * (size_t) width + (size_t) (x0 + xoff)) * 4;
				memcpy(d, s, copy_bytes);
				if (tile_has_alpha && !found_alpha) {
					const int n = x1 - x0;
					for (int i = 0; i < n; i++) {
						if (s[i * 4 + 3] != 255) {
							found_alpha = 1;
							break;
						}
					}
				}
			}
			if (found_alpha) {
				atomic_store_explicit(&band->has_alpha, 1, memory_order_relaxed);
			}
		} else {
			if (atomic_load_explicit(&band->has_alpha, memory_order_relaxed)) {
				atomic_store_explicit(&band->multi_layer_touched, 1, memory_order_relaxed);
			}
			for (int oy = seg_y0; oy < seg_y1; oy++) {
				const int sy = oy - yoff;
				const unsigned char *s = tile + ((size_t) sy * (size_t) ts + (size_t) x0) * 4;
				unsigned char *d = dst_base + ((size_t) (oy - by_start) * (size_t) width + (size_t) (x0 + xoff)) * 4;
				const int n = x1 - x0;

				for (int i = 0; i < n; i++, s += 4, d += 4) {
					const unsigned int an = s[3];
					if (an == 0) {
						continue;
					}
					const unsigned int ae = d[3];
					if (an == 255 || ae == 0) {
						d[0] = s[0];
						d[1] = s[1];
						d[2] = s[2];
						d[3] = s[3];
						continue;
					}
					if (ae == 255) {
						// Fast division-free path for opaque destination (common basemap case)
						const unsigned int inv = 255 - an;
						d[0] = (unsigned char) div255(s[0] * an + d[0] * inv);
						d[1] = (unsigned char) div255(s[1] * an + d[1] * inv);
						d[2] = (unsigned char) div255(s[2] * an + d[2] * inv);
						d[3] = 255;
						continue;
					}
					// General straight-alpha "over" with bit-exact reciprocal LUT (no division)
					const unsigned int we = div255(ae * (255 - an));
					const unsigned int ao = an + we;
					const uint64_t r = alpha_recip[ao];
					const unsigned int half = ao >> 1;
					d[0] = (unsigned char) (((uint64_t) (s[0] * an + d[0] * we + half) * r) >> 24);
					d[1] = (unsigned char) (((uint64_t) (s[1] * an + d[1] * we + half) * r) >> 24);
					d[2] = (unsigned char) (((uint64_t) (s[2] * an + d[2] * we + half) * r) >> 24);
					d[3] = (unsigned char) ao;
				}
			}
		}
	}
}

/* Worker state & Tile decoders (with safe error handling and zero-copy direct decode) */

struct worker {
	pthread_t thread;
	int id;
	struct pipeline *p;
	unsigned char *tile;
	JSAMPROW *rows;
	unsigned char *tiff_raw_tb;
	unsigned char *png_filt_buf;
	size_t png_filt_cap;
	struct libdeflate_compressor *deflate_comp;
	ZSTD_CCtx *zstd_ctx;
	struct lzw_state lzw;
};

struct my_jpeg_err {
	struct jpeg_error_mgr pub;
	jmp_buf setjmp_buf;
	char msg[JMSG_LENGTH_MAX];
};

static void my_jpeg_error_exit(j_common_ptr cinfo) {
	struct my_jpeg_err *myerr = (struct my_jpeg_err *) cinfo->err;
	(*cinfo->err->format_message)(cinfo, myerr->msg);
	longjmp(myerr->setjmp_buf, 1);
}

// Returns 0 on success, -1 on error. Sets *direct_written=1 if decoded straight into band buffer.
static int decode_jpeg(struct worker *w, const unsigned char *data, size_t len, unsigned char *direct_dst, size_t direct_stride, int *direct_written, const char *url) {
	int ts = w->p->tilesize;
	struct jpeg_decompress_struct cinfo;
	struct my_jpeg_err jerr;
	*direct_written = 0;

	cinfo.err = jpeg_std_error(&jerr.pub);
	jerr.pub.error_exit = my_jpeg_error_exit;
	if (setjmp(jerr.setjmp_buf)) {
		char errbuf[512];
		snprintf(errbuf, sizeof(errbuf), "JPEG error %s: %s", url, jerr.msg);
		jpeg_destroy_decompress(&cinfo);
		pipeline_set_error(w->p, errbuf);
		return -1;
	}

	jpeg_create_decompress(&cinfo);
	jpeg_mem_src(&cinfo, (unsigned char *) data, len);
	jpeg_read_header(&cinfo, TRUE);

	if (cinfo.image_width != (unsigned int) ts || cinfo.image_height != (unsigned int) ts) {
		char errbuf[256];
		snprintf(errbuf, sizeof(errbuf), "Got %ux%u tile, not %d (%s)", cinfo.image_width, cinfo.image_height, ts, url);
		jpeg_destroy_decompress(&cinfo);
		pipeline_set_error(w->p, errbuf);
		return -1;
	}

	int cmyk = cinfo.jpeg_color_space == JCS_CMYK || cinfo.jpeg_color_space == JCS_YCCK;
	int use_direct = 0;
	if (cmyk) {
		cinfo.out_color_space = JCS_CMYK;
	} else {
#ifdef JCS_EXTENSIONS
		cinfo.out_color_space = JCS_EXT_RGBA;
		if (direct_dst != NULL) {
			use_direct = 1;
		}
#else
		cinfo.out_color_space = cinfo.jpeg_color_space == JCS_GRAYSCALE ? JCS_GRAYSCALE : JCS_RGB;
#endif
	}
	jpeg_start_decompress(&cinfo);

	if (use_direct && cinfo.output_components == 4) {
		for (int r = 0; r < ts; r++) {
			w->rows[r] = direct_dst + (size_t) r * direct_stride;
		}
		*direct_written = 1;
	} else {
		for (int r = 0; r < ts; r++) {
			w->rows[r] = w->tile + (size_t) r * (size_t) ts * 4;
		}
	}

	while (cinfo.output_scanline < cinfo.output_height) {
		jpeg_read_scanlines(&cinfo, w->rows + cinfo.output_scanline, cinfo.output_height - cinfo.output_scanline);
	}

	int comps = cinfo.output_components;
	if (cmyk || comps != 4) {
		for (int y = 0; y < ts; y++) {
			unsigned char *row = w->rows[y];
			if (cmyk) {
				for (int x = 0; x < ts; x++) {
					unsigned int c = row[4 * x], m = row[4 * x + 1], ye = row[4 * x + 2], k = row[4 * x + 3];
					if (!cinfo.saw_Adobe_marker) {
						c = 255 - c;
						m = 255 - m;
						ye = 255 - ye;
						k = 255 - k;
					}
					row[4 * x + 0] = (unsigned char) div255(c * k);
					row[4 * x + 1] = (unsigned char) div255(m * k);
					row[4 * x + 2] = (unsigned char) div255(ye * k);
					row[4 * x + 3] = 255;
				}
			} else if (comps == 3) {
				for (int x = ts - 1; x >= 0; x--) {
					unsigned char r = row[3 * x], g = row[3 * x + 1], b = row[3 * x + 2];
					row[4 * x + 0] = r;
					row[4 * x + 1] = g;
					row[4 * x + 2] = b;
					row[4 * x + 3] = 255;
				}
			} else {
				for (int x = ts - 1; x >= 0; x--) {
					unsigned char v = row[x];
					row[4 * x + 0] = v;
					row[4 * x + 1] = v;
					row[4 * x + 2] = v;
					row[4 * x + 3] = 255;
				}
			}
		}
	}

	jpeg_finish_decompress(&cinfo);
	jpeg_destroy_decompress(&cinfo);
	return 0;
}

// Returns 0 on success, -1 on error. Sets *has_alpha_chan and *direct_written.
static int decode_png(struct worker *w, const unsigned char *data, size_t len, unsigned char *direct_dst, size_t direct_stride, int *direct_written, int *has_alpha_chan, const char *url) {
	int ts = w->p->tilesize;
	png_image image;
	memset(&image, 0, sizeof(image));
	image.version = PNG_IMAGE_VERSION;
	*direct_written = 0;

	if (!png_image_begin_read_from_memory(&image, data, len)) {
		char errbuf[512];
		snprintf(errbuf, sizeof(errbuf), "PNG error %s: %s", url, image.message);
		pipeline_set_error(w->p, errbuf);
		return -1;
	}
	if (image.width != (unsigned int) ts || image.height != (unsigned int) ts) {
		char errbuf[256];
		snprintf(errbuf, sizeof(errbuf), "Got %ux%u tile, not %d (%s)", image.width, image.height, ts, url);
		png_image_free(&image);
		pipeline_set_error(w->p, errbuf);
		return -1;
	}

	*has_alpha_chan = (image.format & PNG_FORMAT_FLAG_ALPHA) != 0;
	image.format = PNG_FORMAT_RGBA;

	unsigned char *dst = w->tile;
	png_int_32 stride = ts * 4;
	if (direct_dst != NULL) {
		dst = direct_dst;
		stride = (png_int_32) direct_stride;
		*direct_written = 1;
	}

	if (!png_image_finish_read(&image, NULL, dst, stride, NULL)) {
		char errbuf[512];
		snprintf(errbuf, sizeof(errbuf), "PNG error %s: %s", url, image.message);
		png_image_free(&image);
		pipeline_set_error(w->p, errbuf);
		return -1;
	}
	return 0;
}

static void mark_tile_complete(struct pipeline *p, unsigned int tx, unsigned int ty, int layer, int missing_on_layer0) {
	int b0, b1;
	tile_band_range(p, ty, &b0, &b1);

	int notify = 0;
	for (int bi = b0; bi <= b1; bi++) {
		struct band *band = &p->bands[bi % p->window_size];
		if (missing_on_layer0) {
			atomic_store_explicit(&band->has_alpha, 1, memory_order_relaxed);
		}
		if (atomic_fetch_sub(&band->remaining, 1) == 1) {
			notify = 1;
		}
	}

	if (notify) {
		pthread_mutex_lock(&p->band_lock);
		pthread_cond_signal(&p->band_ready_cond);
		pthread_mutex_unlock(&p->band_lock);
	}

	// Per-tile layer pipelining: immediately dispatch layer+1 for (tx, ty)
	if (layer + 1 < p->nurls && !atomic_load_explicit(&p->fatal_error, memory_order_relaxed)) {
		struct fetch_req req = {tx, ty, layer + 1, 0};
		frq_push(&p->frq, req, p->multi);
	}
}

static void process_decode_task(struct worker *w, struct task *t) {
	struct pipeline *p = w->p;
	struct buffer *b = t->data;

	if (atomic_load_explicit(&p->fatal_error, memory_order_relaxed)) {
		goto cleanup;
	}

	int xoff = (int) ((long long) (t->tx - p->tx1) * p->tilesize - p->xa);
	int yoff = (int) ((long long) (t->ty - p->ty1) * p->tilesize - p->ya);

	// Check if eligible for zero-copy direct decode into band buffer (Layer 0, fully inside 1 band)
	unsigned char *direct_dst = NULL;
	size_t direct_stride = (size_t) p->width * 4;
	struct band *direct_band = NULL;
	if (t->layer == 0 && xoff >= 0 && xoff + p->tilesize <= p->width && yoff >= 0 && yoff + p->tilesize <= p->height) {
		int b0 = yoff / BAND_HEIGHT;
		int b1 = (yoff + p->tilesize - 1) / BAND_HEIGHT;
		if (b0 == b1) {
			direct_band = &p->bands[b0 % p->window_size];
			direct_dst = direct_band->buf + ((size_t) (yoff - direct_band->y_start) * (size_t) p->width + (size_t) xoff) * 4;
		}
	}

	int direct_written = 0;
	int tile_has_alpha = 0;
	int ok = 0;

	if (b->len >= 4 && memcmp(b->buf, "\x89PNG", 4) == 0) {
		if (decode_png(w, b->buf, b->len, direct_dst, direct_stride, &direct_written, &tile_has_alpha, t->url) != 0) {
			goto cleanup;
		}
		ok = 1;
	} else if (b->len >= 2 && memcmp(b->buf, "\xFF\xD8", 2) == 0) {
		if (decode_jpeg(w, b->buf, b->len, direct_dst, direct_stride, &direct_written, t->url) != 0) {
			goto cleanup;
		}
		tile_has_alpha = 0;
		ok = 1;
	} else {
		if (b->len != 0) {
			fprintf(stderr, "Don't recognize file format: %s\n", t->url);
		}
		mark_tile_complete(p, t->tx, t->ty, t->layer, t->layer == 0);
		goto cleanup;
	}

	if (ok) {
		if (t->cache_path != NULL) {
			cache_store(t->cache_path, w->id, b->buf, b->len);
		}

		if (direct_written) {
			// If PNG had an alpha channel, scan the directly decoded region while hot in L1/L2 cache
			if (tile_has_alpha && !atomic_load_explicit(&direct_band->has_alpha, memory_order_relaxed)) {
				int found = 0;
				for (int r = 0; r < p->tilesize && !found; r++) {
					const unsigned char *row = direct_dst + (size_t) r * direct_stride;
					for (int c = 0; c < p->tilesize; c++) {
						if (row[c * 4 + 3] != 255) {
							found = 1;
							break;
						}
					}
				}
				if (found) {
					atomic_store_explicit(&direct_band->has_alpha, 1, memory_order_relaxed);
				}
			}
		} else {
			composite_into_bands(p, w->tile, xoff, yoff, t->layer, tile_has_alpha);
		}

		mark_tile_complete(p, t->tx, t->ty, t->layer, 0);
	}

cleanup:
	pool_put(b);
	free(t->url);
	free(t->cache_path);
}

static void process_cache_check_task(struct worker *w, struct task *t) {
	struct pipeline *p = w->p;
	if (atomic_load_explicit(&p->fatal_error, memory_order_relaxed)) {
		free(t->url);
		free(t->cache_path);
		return;
	}

	struct buffer *b = pool_get();
	if (cache_load(t->cache_path, b)) {
		pipeline_report_progress(p, t->url, " (cached)");
		t->data = b;
		free(t->cache_path);
		t->cache_path = NULL; // already cached
		process_decode_task(w, t);
		return;
	}

	pool_put(b);
	free(t->url);
	free(t->cache_path);

	// Cache miss: ask main curl thread to fetch over HTTP
	struct fetch_req req = {t->tx, t->ty, t->layer, 1};
	frq_push(&p->frq, req, p->multi);
}

static void process_encode_task(struct worker *w, struct task *t) {
	struct encode_job *ej = t->enc;
	if (t->kind == TASK_ENCODE_PNG_STRIP) {
		size_t need = (size_t) t->row_count * ((size_t) ej->width * (size_t) ej->spp + 1);
		if (need > w->png_filt_cap) {
			free(w->png_filt_buf);
			w->png_filt_buf = xmalloc(need);
			w->png_filt_cap = need;
		}
		const unsigned char *src = ej->band_rgba + (size_t) t->row_start * (size_t) ej->width * 4;
		png_filter_strip(src, ej->width, t->row_count, ej->spp, ej->level > 0, w->png_filt_buf);
		png_compress_strip(w->png_filt_buf, need, ej->level, &ej->png_results[t->part_idx]);
	} else {
		// TASK_ENCODE_TIFF_TILE
		struct tiff_tile_result *res = &ej->tiff_results[t->part_idx];
		res->tile_id = t->tile_id;
		tiff_compress_tile(
			ej->band_rgba, ej->width, ej->band_rows, t->tx_px, ej->spp,
			ej->compression, ej->level,
			w->deflate_comp, w->zstd_ctx, &w->lzw,
			w->tiff_raw_tb, res);
	}

	pthread_mutex_lock(&ej->lock);
	if (--ej->remaining == 0) {
		pthread_cond_signal(&ej->done_cond);
	}
	pthread_mutex_unlock(&ej->lock);
}

static void *worker_main(void *arg) {
	struct worker *w = arg;
	struct task t;
	while (wq_pop(&w->p->wq, &t)) {
		if (t.kind == TASK_ENCODE_PNG_STRIP || t.kind == TASK_ENCODE_TIFF_TILE) {
			process_encode_task(w, &t);
		} else {
			if (t.kind == TASK_CACHE_CHECK) {
				process_cache_check_task(w, &t);
			} else {
				process_decode_task(w, &t);
			}
			atomic_fetch_sub_explicit(&w->p->wq.pending_lo, 1, memory_order_relaxed);
		}
	}
	return NULL;
}

/* Band encoding helpers (run on writer thread, fan out compression to worker pool) */

static int encode_and_write_png_band(struct pipeline *p, const unsigned char *band_rgba, int rows) {
	struct png_writer *pw = &p->pngw;
	int nparts = p->threads;
	if (nparts > rows) nparts = rows;
	if (nparts < 1) nparts = 1;
	// Keep strips at least 16 rows for good deflate compression ratio
	while (nparts > 1 && rows / nparts < 16) {
		nparts--;
	}

	struct png_chunk_result *results = xcalloc((size_t) nparts, sizeof(struct png_chunk_result));
	struct task *tasks = xcalloc((size_t) nparts, sizeof(struct task));

	struct encode_job ej;
	pthread_mutex_init(&ej.lock, NULL);
	pthread_cond_init(&ej.done_cond, NULL);
	ej.remaining = nparts;
	ej.band_rgba = band_rgba;
	ej.width = p->width;
	ej.band_rows = rows;
	ej.spp = pw->spp;
	ej.level = pw->level;
	ej.png_results = results;
	ej.tiff_results = NULL;

	int base = rows / nparts;
	int rem = rows % nparts;
	int y = 0;
	for (int i = 0; i < nparts; i++) {
		int cnt = base + (i < rem ? 1 : 0);
		tasks[i].kind = TASK_ENCODE_PNG_STRIP;
		tasks[i].enc = &ej;
		tasks[i].part_idx = i;
		tasks[i].row_start = y;
		tasks[i].row_count = cnt;
		y += cnt;
	}

	wq_push_hi_batch(&p->wq, tasks, nparts);

	pthread_mutex_lock(&ej.lock);
	while (ej.remaining > 0) {
		pthread_cond_wait(&ej.done_cond, &ej.lock);
	}
	pthread_mutex_unlock(&ej.lock);

	int rc = 0;
	for (int i = 0; i < nparts; i++) {
		if (rc == 0 && fwrite(results[i].idat_frame, 1, results[i].frame_len, pw->fp) != results[i].frame_len) {
			rc = -1;
		}
		pw->running_adler = zng_adler32_combine(pw->running_adler, results[i].adler, (z_off64_t) results[i].uncomp_len);
		free(results[i].idat_frame);
	}
	pw->rows_written += rows;

	pthread_mutex_destroy(&ej.lock);
	pthread_cond_destroy(&ej.done_cond);
	free(results);
	free(tasks);
	return rc;
}

static int encode_and_write_tiff_band(struct pipeline *p, const unsigned char *band_rgba, int y_start, int rows) {
	struct tiff_writer *tw = &p->tiffw;
	int ntx_tiff = (p->width + TIFF_TILE - 1) / TIFF_TILE;

	struct tiff_tile_result *results = xcalloc((size_t) ntx_tiff, sizeof(struct tiff_tile_result));
	struct task *tasks = xcalloc((size_t) ntx_tiff, sizeof(struct task));

	struct encode_job ej;
	pthread_mutex_init(&ej.lock, NULL);
	pthread_cond_init(&ej.done_cond, NULL);
	ej.remaining = ntx_tiff;
	ej.band_rgba = band_rgba;
	ej.width = p->width;
	ej.band_rows = rows;
	ej.spp = tw->spp;
	ej.compression = tw->compression;
	ej.level = tw->level;
	ej.png_results = NULL;
	ej.tiff_results = results;

	for (int i = 0; i < ntx_tiff; i++) {
		int tx_px = i * TIFF_TILE;
		tasks[i].kind = TASK_ENCODE_TIFF_TILE;
		tasks[i].enc = &ej;
		tasks[i].part_idx = i;
		tasks[i].tx_px = tx_px;
		tasks[i].tile_id = TIFFComputeTile(tw->tif, (uint32_t) tx_px, (uint32_t) y_start, 0, 0);
	}

	wq_push_hi_batch(&p->wq, tasks, ntx_tiff);

	pthread_mutex_lock(&ej.lock);
	while (ej.remaining > 0) {
		pthread_cond_wait(&ej.done_cond, &ej.lock);
	}
	pthread_mutex_unlock(&ej.lock);

	int rc = 0;
	for (int i = 0; i < ntx_tiff; i++) {
		if (rc == 0 && TIFFWriteRawTile(tw->tif, results[i].tile_id, results[i].comp, (tmsize_t) results[i].comp_len) < 0) {
			rc = -1;
		}
		free(results[i].comp);
	}
	tw->bands_written++;

	pthread_mutex_destroy(&ej.lock);
	pthread_cond_destroy(&ej.done_cond);
	free(results);
	free(tasks);
	return rc;
}

/* Rare-case upgrade from optimistic RGB -> RGBA if band k > 0 turns out transparent */

static int png_upgrade_to_rgba(struct pipeline *p) {
	struct png_writer *pw = &p->pngw;
	int prev_rows = pw->rows_written;
	if (png_writer_finish(pw, prev_rows) != 0) {
		return -1;
	}

	size_t tmplen = strlen(p->outfile) + 32;
	char *tmp = xmalloc(tmplen);
	snprintf(tmp, tmplen, "%s.%ld.rgb.tmp", p->outfile, (long) getpid());
	if (rename(p->outfile, tmp) != 0) {
		perror("rename");
		free(tmp);
		return -1;
	}

	if (png_writer_start(pw, p->outfile, p->width, p->height, 4, p->compress_level) != 0) {
		unlink(tmp);
		free(tmp);
		return -1;
	}

	FILE *in = fopen(tmp, "rb");
	if (in == NULL) {
		perror(tmp);
		unlink(tmp);
		free(tmp);
		return -1;
	}

	png_structp rpng = png_create_read_struct(PNG_LIBPNG_VER_STRING, NULL, NULL, NULL);
	png_infop rinfo = rpng ? png_create_info_struct(rpng) : NULL;
	if (!rpng || !rinfo || setjmp(png_jmpbuf(rpng))) {
		if (rpng) png_destroy_read_struct(&rpng, &rinfo, NULL);
		fclose(in);
		unlink(tmp);
		free(tmp);
		return -1;
	}

	png_init_io(rpng, in);
	png_read_info(rpng, rinfo);
	png_set_add_alpha(rpng, 0xFF, PNG_FILLER_AFTER);
	png_read_update_info(rpng, rinfo);

	unsigned char *band_buf = xmalloc((size_t) p->width * BAND_HEIGHT * 4);
	png_bytep row_ptrs[BAND_HEIGHT];
	for (int r = 0; r < BAND_HEIGHT; r++) {
		row_ptrs[r] = band_buf + (size_t) r * (size_t) p->width * 4;
	}

	int rc = 0;
	for (int y = 0; y < prev_rows; y += BAND_HEIGHT) {
		int cnt = prev_rows - y < BAND_HEIGHT ? prev_rows - y : BAND_HEIGHT;
		png_read_rows(rpng, row_ptrs, NULL, (png_uint_32) cnt);
		if (encode_and_write_png_band(p, band_buf, cnt) != 0) {
			rc = -1;
			break;
		}
	}

	free(band_buf);
	png_destroy_read_struct(&rpng, &rinfo, NULL);
	fclose(in);
	unlink(tmp);
	free(tmp);
	return rc;
}

static int tiff_upgrade_to_rgba(struct pipeline *p) {
	struct tiff_writer *tw = &p->tiffw;
	int prev_bands = tw->bands_written;
	tiff_writer_close(tw);

	size_t tmplen = strlen(p->outfile) + 32;
	char *tmp = xmalloc(tmplen);
	snprintf(tmp, tmplen, "%s.%ld.rgb.tmp", p->outfile, (long) getpid());
	if (rename(p->outfile, tmp) != 0) {
		perror("rename");
		free(tmp);
		return -1;
	}

	if (tiff_writer_start(tw, p->outfile, p->width, p->height, 4, p->tiff_compression, p->compress_level, p->px, p->py, p->minx, p->maxy) != 0) {
		unlink(tmp);
		free(tmp);
		return -1;
	}

	TIFF *old = TIFFOpen(tmp, "r");
	if (old == NULL) {
		unlink(tmp);
		free(tmp);
		return -1;
	}

	unsigned char *band_buf = xmalloc((size_t) p->width * BAND_HEIGHT * 4);
	unsigned char *rgb_tile = xmalloc((size_t) TIFF_TILE * TIFF_TILE * 3);
	int rc = 0;

	for (int bi = 0; bi < prev_bands && rc == 0; bi++) {
		int y_start = bi * BAND_HEIGHT;
		int rows = p->height - y_start < BAND_HEIGHT ? p->height - y_start : BAND_HEIGHT;
		for (int tx_px = 0; tx_px < p->width; tx_px += TIFF_TILE) {
			uint32_t tid = TIFFComputeTile(old, (uint32_t) tx_px, (uint32_t) y_start, 0, 0);
			if (TIFFReadEncodedTile(old, tid, rgb_tile, (tmsize_t) TIFF_TILE * TIFF_TILE * 3) < 0) {
				rc = -1;
				break;
			}
			int cols = p->width - tx_px < TIFF_TILE ? p->width - tx_px : TIFF_TILE;
			for (int r = 0; r < rows; r++) {
				const unsigned char *s = rgb_tile + (size_t) r * TIFF_TILE * 3;
				unsigned char *d = band_buf + ((size_t) r * (size_t) p->width + (size_t) tx_px) * 4;
				for (int c = 0; c < cols; c++, s += 3, d += 4) {
					d[0] = s[0];
					d[1] = s[1];
					d[2] = s[2];
					d[3] = 255;
				}
			}
		}
		if (rc == 0) {
			rc = encode_and_write_tiff_band(p, band_buf, y_start, rows);
		}
	}

	free(rgb_tile);
	free(band_buf);
	TIFFClose(old);
	unlink(tmp);
	free(tmp);
	return rc;
}

static int band_check_has_alpha(const struct band *b, int width) {
	if (!atomic_load_explicit(&b->has_alpha, memory_order_relaxed)) {
		return 0;
	}
	// If layer > 0 painted over transparent layer 0 pixels, verify whether any alpha < 255 remains
	if (atomic_load_explicit(&b->multi_layer_touched, memory_order_relaxed)) {
		size_t pixels = (size_t) width * (size_t) b->rows;
		const unsigned char *buf = b->buf;
		for (size_t i = 0; i < pixels; i++) {
			if (buf[i * 4 + 3] != 255) {
				return 1;
			}
		}
		return 0;
	}
	return 1;
}

static void *writer_main(void *arg) {
	struct pipeline *p = arg;
	int cur_spp = 0;

	for (int bi = 0; bi < p->nbands; bi++) {
		struct band *band = &p->bands[bi % p->window_size];

		pthread_mutex_lock(&p->band_lock);
		while ((band->index != bi || atomic_load(&band->remaining) > 0) && !atomic_load(&p->fatal_error)) {
			pthread_cond_wait(&p->band_ready_cond, &p->band_lock);
		}
		pthread_mutex_unlock(&p->band_lock);

		if (atomic_load(&p->fatal_error)) {
			break;
		}

		int has_alpha = band_check_has_alpha(band, p->width);

		if (bi == 0) {
			if (p->channel_mode == CHANNELS_RGB) {
				cur_spp = 3;
			} else if (p->channel_mode == CHANNELS_RGBA) {
				cur_spp = 4;
			} else if (has_alpha) {
				cur_spp = 4;
			} else if (p->outfile == NULL && p->nbands > p->window_size) {
				// Non-seekable stdout with streaming bands: use RGBA safely
				cur_spp = 4;
			} else {
				// If stdout and all bands fit in window, wait for remaining bands to know exact opacity
				if (p->outfile == NULL && p->nbands > 1) {
					int any_alpha = 0;
					for (int j = 1; j < p->nbands; j++) {
						struct band *bj = &p->bands[j % p->window_size];
						pthread_mutex_lock(&p->band_lock);
						while ((bj->index != j || atomic_load(&bj->remaining) > 0) && !atomic_load(&p->fatal_error)) {
							pthread_cond_wait(&p->band_ready_cond, &p->band_lock);
						}
						pthread_mutex_unlock(&p->band_lock);
						if (atomic_load(&p->fatal_error)) break;
						if (band_check_has_alpha(bj, p->width)) {
							any_alpha = 1;
						}
					}
					if (atomic_load(&p->fatal_error)) break;
					cur_spp = any_alpha ? 4 : 3;
				} else {
					cur_spp = 3;
				}
			}

			if (p->outfmt == OUTFMT_PNG) {
				if (png_writer_start(&p->pngw, p->outfile, p->width, p->height, cur_spp, p->compress_level) != 0) {
					pipeline_set_error(p, "Failed to initialize PNG output");
					break;
				}
			} else {
				if (tiff_writer_start(&p->tiffw, p->outfile, p->width, p->height, cur_spp, p->tiff_compression, p->compress_level, p->px, p->py, p->minx, p->maxy) != 0) {
					pipeline_set_error(p, "Failed to initialize GeoTIFF output");
					break;
				}
			}
		} else if (has_alpha && cur_spp == 3 && p->channel_mode == CHANNELS_AUTO && p->outfile != NULL) {
			// Rare case: band 0 was opaque, later band has transparency -> lossless upgrade to RGBA
			cur_spp = 4;
			int rc = (p->outfmt == OUTFMT_PNG) ? png_upgrade_to_rgba(p) : tiff_upgrade_to_rgba(p);
			if (rc != 0) {
				pipeline_set_error(p, "Failed to upgrade output from RGB to RGBA");
				break;
			}
		}

		int rc;
		if (p->outfmt == OUTFMT_PNG) {
			rc = encode_and_write_png_band(p, band->buf, band->rows);
		} else {
			rc = encode_and_write_tiff_band(p, band->buf, band->y_start, band->rows);
		}
		if (rc != 0) {
			pipeline_set_error(p, "Failed writing encoded output band");
			break;
		}

		// Recycle this band slot for band (bi + window_size) and wake fetcher
		pthread_mutex_lock(&p->band_lock);
		p->next_write_band = bi + 1;
		int next_bi = bi + p->window_size;
		if (next_bi < p->nbands) {
			band_prepare(p, band, next_bi);
			p->window_tail_band = next_bi + 1;
		}
		pthread_mutex_unlock(&p->band_lock);

		if (p->multi != NULL) {
			curl_multi_wakeup(p->multi);
		}
	}

	p->final_spp = cur_spp;

	if (!atomic_load(&p->fatal_error)) {
		if (p->outfmt == OUTFMT_PNG && p->pngw.started) {
			if (png_writer_finish(&p->pngw, 0) != 0) {
				pipeline_set_error(p, "Failed finalizing PNG output");
			}
		} else if (p->outfmt == OUTFMT_GEOTIFF && p->tiffw.started) {
			tiff_writer_close(&p->tiffw);
		}
	} else {
		if (p->outfmt == OUTFMT_PNG && p->pngw.fp != NULL && p->outfile != NULL) {
			fclose(p->pngw.fp);
			p->pngw.fp = NULL;
		} else if (p->outfmt == OUTFMT_GEOTIFF && p->tiffw.started) {
			tiff_writer_close(&p->tiffw);
		}
	}

	return NULL;
}

/* Parallel downloading with curl_multi + sliding band window */

struct slot {
	CURL *easy;
	struct buffer *data;
	char *url;
	char *cache_path;
	unsigned int tx;
	unsigned int ty;
	int layer;
	unsigned int attempt;
	int busy;
};

struct retry_entry {
	unsigned int tx;
	unsigned int ty;
	int layer;
	unsigned int attempt;
	double ready_at;
};

static void run_fetcher(struct pipeline *p, int parallel, unsigned int retries, unsigned int retry_delay, const char *socks5_hostname) {
	struct slot *slots = xcalloc((size_t) parallel, sizeof(struct slot));
	uint64_t rng = ((uint64_t) getpid() << 32) ^ (uint64_t) time(NULL) ^ 0x9E3779B97F4A7C15ULL;
	if (rng == 0) rng = 1;

	for (int i = 0; i < parallel; i++) {
		struct slot *s = &slots[i];
		s->url = xmalloc(p->maxurl);
		s->easy = curl_easy_init();
		if (s->easy == NULL) {
			pipeline_set_error(p, "curl_easy_init failed");
			goto cleanup;
		}
		curl_easy_setopt(s->easy, CURLOPT_PRIVATE, s);
		curl_easy_setopt(s->easy, CURLOPT_FOLLOWLOCATION, 1L);
		curl_easy_setopt(s->easy, CURLOPT_USERAGENT, "tile-stitch/2.0.0");
		curl_easy_setopt(s->easy, CURLOPT_CONNECTTIMEOUT, 15L);
		curl_easy_setopt(s->easy, CURLOPT_TIMEOUT, 60L);
		curl_easy_setopt(s->easy, CURLOPT_MAXFILESIZE_LARGE, (curl_off_t) MAX_TILE_BYTES);
		curl_easy_setopt(s->easy, CURLOPT_PIPEWAIT, 1L);
		curl_easy_setopt(s->easy, CURLOPT_WRITEFUNCTION, curl_receive);
		if (socks5_hostname != NULL) {
			curl_easy_setopt(s->easy, CURLOPT_PROXY, socks5_hostname);
			curl_easy_setopt(s->easy, CURLOPT_PROXYTYPE, CURLPROXY_SOCKS5_HOSTNAME);
		}
	}

	struct retry_entry *pending = NULL;
	size_t npending = 0, pending_cap = 0;

	// Local queue of ready HTTP fetches (cache misses or non-cached layer>0 followups)
	struct fetch_req *http_ready = NULL;
	size_t http_head = 0, http_count = 0, http_cap = 0;

	unsigned int next_row = 0; // next source tile row (0 .. nty - 1) to enqueue for layer 0
	unsigned int next_col = 0; // next column (0 .. ntx - 1) within next_row
	int active = 0;
	const int max_pending_lo = parallel * 2 + p->threads * 4;
	size_t cache_buf_sz = p->cache_dir ? strlen(p->cache_dir) + 96 : 0;

	while (!atomic_load(&p->fatal_error)) {
		// Check if all bands have been written
		pthread_mutex_lock(&p->band_lock);
		int tail_band = p->window_tail_band;
		int done_bands = (p->next_write_band >= p->nbands);
		pthread_mutex_unlock(&p->band_lock);
		if (done_bands) {
			break;
		}

		// Drain worker -> fetcher requests (cache misses & next-layer triggers)
		struct fetch_req req;
		while (frq_pop(&p->frq, &req)) {
			if (p->cache_dir != NULL && !req.skip_cache) {
				// Layer > 0 with cache enabled: check cache in worker pool first
				struct task t;
				memset(&t, 0, sizeof(t));
				t.kind = TASK_CACHE_CHECK;
				t.tx = req.tx;
				t.ty = req.ty;
				t.layer = req.layer;
				t.url = xmalloc(p->maxurl);
				template_expand(&p->templates[req.layer], p->zoom, req.tx, req.ty, &rng, t.url);
				t.cache_path = xmalloc(cache_buf_sz);
				cache_path_buf(t.cache_path, cache_buf_sz, p->cache_dir, &p->templates[req.layer], p->zoom, req.tx, req.ty);
				wq_push_lo(&p->wq, t);
			} else {
				if (http_count == http_cap) {
					size_t ncap = http_cap ? http_cap * 2 : 64;
					struct fetch_req *nh = xmalloc(ncap * sizeof(struct fetch_req));
					size_t first = http_cap - http_head;
					if (first > http_count) first = http_count;
					if (first > 0) memcpy(nh, http_ready + http_head, first * sizeof(struct fetch_req));
					if (http_count > first) memcpy(nh + first, http_ready, (http_count - first) * sizeof(struct fetch_req));
					free(http_ready);
					http_ready = nh;
					http_cap = ncap;
					http_head = 0;
				}
				http_ready[(http_head + http_count) % http_cap] = req;
				http_count++;
			}
		}

		// Dispatch new Layer 0 tiles whose overlapping bands are within [0, tail_band)
		while (next_row < p->nty) {
			int b0, b1;
			tile_band_range(p, p->ty1 + next_row, &b0, &b1);
			if (b1 >= tail_band) {
				break; // Wait for writer to advance band window
			}

			// Backpressure: don't flood decode/cache queue beyond memory bound
			if (p->cache_dir != NULL) {
				if (atomic_load_explicit(&p->wq.pending_lo, memory_order_relaxed) >= max_pending_lo) {
					break;
				}
				unsigned int tx = p->tx1 + next_col;
				unsigned int ty = p->ty1 + next_row;
				struct task t;
				memset(&t, 0, sizeof(t));
				t.kind = TASK_CACHE_CHECK;
				t.tx = tx;
				t.ty = ty;
				t.layer = 0;
				t.url = xmalloc(p->maxurl);
				template_expand(&p->templates[0], p->zoom, tx, ty, &rng, t.url);
				t.cache_path = xmalloc(cache_buf_sz);
				cache_path_buf(t.cache_path, cache_buf_sz, p->cache_dir, &p->templates[0], p->zoom, tx, ty);
				wq_push_lo(&p->wq, t);
			} else {
				if (http_count >= (size_t) parallel * 2) {
					break;
				}
				struct fetch_req nr = {p->tx1 + next_col, p->ty1 + next_row, 0, 1};
				if (http_count == http_cap) {
					size_t ncap = http_cap ? http_cap * 2 : 64;
					struct fetch_req *nh = xmalloc(ncap * sizeof(struct fetch_req));
					size_t first = http_cap - http_head;
					if (first > http_count) first = http_count;
					if (first > 0) memcpy(nh, http_ready + http_head, first * sizeof(struct fetch_req));
					if (http_count > first) memcpy(nh + first, http_ready, (http_count - first) * sizeof(struct fetch_req));
					free(http_ready);
					http_ready = nh;
					http_cap = ncap;
					http_head = 0;
				}
				http_ready[(http_head + http_count) % http_cap] = nr;
				http_count++;
			}

			next_col++;
			if (next_col == p->ntx) {
				next_col = 0;
				next_row++;
			}
		}

		// Start HTTP transfers up to parallel limit (apply backpressure if decode queue is full)
		double now = now_seconds();
		while (active < parallel && atomic_load_explicit(&p->wq.pending_lo, memory_order_relaxed) < max_pending_lo) {
			unsigned int tx = 0, ty = 0;
			int layer = -1;
			unsigned int attempt = 0;

			for (size_t r = 0; r < npending; r++) {
				if (pending[r].ready_at <= now) {
					tx = pending[r].tx;
					ty = pending[r].ty;
					layer = pending[r].layer;
					attempt = pending[r].attempt;
					pending[r] = pending[--npending];
					break;
				}
			}
			if (layer < 0) {
				if (http_count == 0) {
					break;
				}
				struct fetch_req hr = http_ready[http_head];
				http_head = (http_head + 1) % http_cap;
				http_count--;
				tx = hr.tx;
				ty = hr.ty;
				layer = hr.layer;
				attempt = 0;
			}

			struct slot *s = slots;
			while (s->busy) s++;

			template_expand(&p->templates[layer], p->zoom, tx, ty, &rng, s->url);
			if (p->cache_dir != NULL) {
				s->cache_path = xmalloc(cache_buf_sz);
				cache_path_buf(s->cache_path, cache_buf_sz, p->cache_dir, &p->templates[layer], p->zoom, tx, ty);
			} else {
				s->cache_path = NULL;
			}

			s->data = pool_get();
			s->tx = tx;
			s->ty = ty;
			s->layer = layer;
			s->attempt = attempt;
			s->busy = 1;
			curl_easy_setopt(s->easy, CURLOPT_URL, s->url);
			curl_easy_setopt(s->easy, CURLOPT_WRITEDATA, s->data);
			curl_multi_add_handle(p->multi, s->easy);
			active++;
		}

		int completed = 0;
		if (active > 0) {
			int running = 0;
			curl_multi_perform(p->multi, &running);

			CURLMsg *msg;
			int left;
			while ((msg = curl_multi_info_read(p->multi, &left)) != NULL) {
				if (msg->msg != CURLMSG_DONE) {
					continue;
				}
				CURL *easy = msg->easy_handle;
				CURLcode res = msg->data.result;
				struct slot *s;
				curl_easy_getinfo(easy, CURLINFO_PRIVATE, (char **) &s);
				curl_multi_remove_handle(p->multi, easy);
				s->busy = 0;
				active--;
				completed++;

				long status = 0;
				curl_easy_getinfo(easy, CURLINFO_RESPONSE_CODE, &status);

				if (res == CURLE_OK && !retryable_http_status(status)) {
					if (status == 404) {
						pipeline_report_progress(p, s->url, " (missing)");
						pool_put(s->data);
						free(s->cache_path);
						mark_tile_complete(p, s->tx, s->ty, s->layer, s->layer == 0);
					} else {
						pipeline_report_progress(p, s->url, "");
						if (status < 200 || status > 299) {
							free(s->cache_path);
							s->cache_path = NULL;
						}
						struct task t;
						memset(&t, 0, sizeof(t));
						t.kind = TASK_DECODE;
						t.data = s->data;
						t.tx = s->tx;
						t.ty = s->ty;
						t.layer = s->layer;
						t.url = xstrdup(s->url);
						t.cache_path = s->cache_path;
						wq_push_lo(&p->wq, t);
					}
					s->data = NULL;
					s->cache_path = NULL;
					continue;
				}

				if ((res != CURLE_OK && !retryable_curl_error(res)) || s->attempt >= retries) {
					char errbuf[512];
					if (res != CURLE_OK) {
						snprintf(errbuf, sizeof(errbuf), "Can't retrieve %s: %s", s->url, curl_easy_strerror(res));
					} else {
						snprintf(errbuf, sizeof(errbuf), "Can't retrieve %s: HTTP %ld", s->url, status);
					}
					pool_put(s->data);
					free(s->cache_path);
					s->data = NULL;
					s->cache_path = NULL;
					pipeline_set_error(p, errbuf);
					break;
				}

				unsigned int delay = retry_delay;
				unsigned int shift = s->attempt < 31 ? s->attempt : 31;
				if (delay > (UINT_MAX >> shift)) {
					delay = UINT_MAX;
				} else {
					delay <<= shift;
				}
				pthread_mutex_lock(&p->log_lock);
				fprintf(stderr, "Retrying %s in %u seconds (attempt %u of %u)\n",
					s->url, delay, s->attempt + 2, retries + 1);
				pthread_mutex_unlock(&p->log_lock);

				if (npending == pending_cap) {
					pending_cap = pending_cap ? pending_cap * 2 : 16;
					pending = realloc(pending, pending_cap * sizeof(struct retry_entry));
					if (pending == NULL) {
						fprintf(stderr, "Out of memory\n");
						exit(EXIT_FAILURE);
					}
				}
				pending[npending].tx = s->tx;
				pending[npending].ty = s->ty;
				pending[npending].layer = s->layer;
				pending[npending].attempt = s->attempt + 1;
				pending[npending].ready_at = now_seconds() + delay;
				npending++;

				pool_put(s->data);
				free(s->cache_path);
				s->data = NULL;
				s->cache_path = NULL;
			}
		}

		if (completed || http_count > 0) {
			if (active < parallel && atomic_load_explicit(&p->wq.pending_lo, memory_order_relaxed) < max_pending_lo) {
				continue;
			}
		}

		int timeout = 50; // short poll ceiling so worker backpressure wakes smoothly
		if (npending > 0) {
			double earliest = pending[0].ready_at;
			for (size_t r = 1; r < npending; r++) {
				if (pending[r].ready_at < earliest) {
					earliest = pending[r].ready_at;
				}
			}
			double wait_ms = (earliest - now_seconds()) * 1000.0;
			if (wait_ms < timeout) {
				timeout = wait_ms < 1.0 ? 1 : (int) ceil(wait_ms);
			}
		}
		curl_multi_poll(p->multi, NULL, 0, timeout, NULL);
	}

	free(pending);
	free(http_ready);

cleanup:
	for (int i = 0; i < parallel; i++) {
		if (slots[i].busy) {
			curl_multi_remove_handle(p->multi, slots[i].easy);
		}
		if (slots[i].easy != NULL) {
			curl_easy_cleanup(slots[i].easy);
		}
		pool_put(slots[i].data);
		free(slots[i].cache_path);
		free(slots[i].url);
	}
	free(slots);
}

static void write_worldfile(const char *outfile, int outfmt, double px, double py, double minx, double maxy) {
	const char *ext = outfmt == OUTFMT_GEOTIFF ? ".tfw" : ".pnw";

	const char *slash = strrchr(outfile, '/');
	const char *base = slash ? slash + 1 : outfile;
	const char *dot = strrchr(base, '.');
	size_t stem = (dot != NULL && dot != base) ? (size_t) (dot - outfile) : strlen(outfile);

	char *worldfile_filename = xmalloc(stem + strlen(ext) + 1);
	memcpy(worldfile_filename, outfile, stem);
	strcpy(worldfile_filename + stem, ext);

	// ESRI World File uses center of the upper-left pixel
	double wfvals[6];
	wfvals[0] = px;
	wfvals[1] = 0.0;
	wfvals[2] = 0.0;
	wfvals[3] = -py;
	wfvals[4] = minx + px * 0.5;
	wfvals[5] = maxy - py * 0.5;

	FILE *fp = fopen(worldfile_filename, "wt");
	if (fp == NULL) {
		fprintf(stderr, "Failed to open World File `%s'\n", worldfile_filename);
		exit(EXIT_FAILURE);
	}
	for (int i = 0; i < 6; i++) {
		fprintf(fp, "%24.10f\n", wfvals[i]);
	}
	fclose(fp);
	fprintf(stderr, "World file written to '%s'.\n", worldfile_filename);
	free(worldfile_filename);
}

int main(int argc, char **argv) {
	extern int optind;
	extern char *optarg;
	int opt;

	char *outfile = NULL;
	int tilesize = 256;
	int centered = 0;
	int outfmt = OUTFMT_PNG;
	int writeworldfile = 0;
	char *socks5_hostname = NULL;
	unsigned int retries = 0;
	unsigned int retry_delay = 1;
	int parallel = 8;
	int threads = 0;
	char *cache_dir = NULL;
	int compress_level = -1;
	int tiff_compression = COMPRESSION_LZW;
	int channel_mode = CHANNELS_AUTO;

	static struct option long_options[] = {
		{"socks5-hostname", required_argument, NULL, 1},
		{"retry", required_argument, NULL, 2},
		{"retry-delay", required_argument, NULL, 3},
		{"parallel", required_argument, NULL, 4},
		{"threads", required_argument, NULL, 5},
		{"cache-dir", required_argument, NULL, 6},
		{"compress-level", required_argument, NULL, 7},
		{"tiff-compression", required_argument, NULL, 8},
		{"channels", required_argument, NULL, 9},
		{NULL, 0, NULL, 0}
	};

	while ((opt = getopt_long(argc, argv, "o:t:cf:ws:", long_options, NULL)) != -1) {
		switch (opt) {
		case 1:
			socks5_hostname = optarg;
			break;
		case 2:
			retries = parse_unsigned_option("retry count", optarg);
			break;
		case 3:
			retry_delay = parse_unsigned_option("retry delay", optarg);
			break;
		case 4:
			parallel = (int) parse_ranged_option("parallel download count", optarg, 1, 1024);
			break;
		case 5:
			threads = (int) parse_ranged_option("thread count", optarg, 1, 256);
			break;
		case 6:
			cache_dir = optarg;
			break;
		case 7:
			compress_level = (int) parse_ranged_option("compression level", optarg, 0, 22);
			break;
		case 8:
			if (strcmp(optarg, "lzw") == 0) {
				tiff_compression = COMPRESSION_LZW;
			} else if (strcmp(optarg, "deflate") == 0) {
				tiff_compression = COMPRESSION_ADOBE_DEFLATE;
#ifdef COMPRESSION_ZSTD
			} else if (strcmp(optarg, "zstd") == 0) {
				tiff_compression = COMPRESSION_ZSTD;
#endif
			} else if (strcmp(optarg, "none") == 0) {
				tiff_compression = COMPRESSION_NONE;
			} else {
				fprintf(stderr, "Unknown TIFF compression: %s\n", optarg);
				exit(EXIT_FAILURE);
			}
			break;
		case 9:
			if (strcmp(optarg, "auto") == 0) {
				channel_mode = CHANNELS_AUTO;
			} else if (strcmp(optarg, "rgb") == 0) {
				channel_mode = CHANNELS_RGB;
			} else if (strcmp(optarg, "rgba") == 0) {
				channel_mode = CHANNELS_RGBA;
			} else {
				fprintf(stderr, "Unknown channels mode: %s\n", optarg);
				exit(EXIT_FAILURE);
			}
			break;
		case 'o':
			outfile = optarg;
			break;
		case 't':
		case 's':
			tilesize = (int) parse_ranged_option("tile size", optarg, 1, MAX_TILESIZE);
			break;
		case 'c':
			centered = 1;
			break;
		case 'w':
			writeworldfile = 1;
			break;
		case 'f':
			if (strcmp(optarg, "png") == 0) {
				outfmt = OUTFMT_PNG;
			} else if (strcmp(optarg, "geotiff") == 0) {
				outfmt = OUTFMT_GEOTIFF;
			} else {
				fprintf(stderr, "Unknown output format: %s\n", optarg);
				exit(EXIT_FAILURE);
			}
			break;
		default:
			usage(argv);
			exit(EXIT_FAILURE);
		}
	}

	if (argc - optind < 6) {
		usage(argv);
		exit(EXIT_FAILURE);
	}

	double minlat = atof(argv[optind]);
	double minlon = atof(argv[optind + 1]);
	double maxlat = atof(argv[optind + 2]);
	double maxlon = atof(argv[optind + 3]);
	int zoom = atoi(argv[optind + 4]);

	if (zoom < 0 || zoom > MAX_ZOOM) {
		fprintf(stderr, "Zoom %d out of range (0 to %d)\n", zoom, MAX_ZOOM);
		exit(EXIT_FAILURE);
	}

	if (outfmt == OUTFMT_PNG) {
		if (compress_level < 0) {
			compress_level = 3;
		} else if (compress_level > 9) {
			fprintf(stderr, "PNG compression level must be 0 to 9\n");
			exit(EXIT_FAILURE);
		}
		if (outfile == NULL && isatty(1)) {
			fprintf(stderr, "Didn't specify -o and standard output is a terminal\n");
			exit(EXIT_FAILURE);
		}
	} else {
		if (outfile == NULL) {
			fprintf(stderr, "Can't write TIFF to stdout, sorry\n");
			exit(EXIT_FAILURE);
		}
		if (!TIFFIsCODECConfigured((uint16_t) tiff_compression)) {
			fprintf(stderr, "This libtiff doesn't support the requested compression\n");
			exit(EXIT_FAILURE);
		}
		if (compress_level >= 0 && tiff_compression == COMPRESSION_ADOBE_DEFLATE && (compress_level < 1 || compress_level > 9)) {
			fprintf(stderr, "Deflate compression level must be 1 to 9\n");
			exit(EXIT_FAILURE);
		}
		if (compress_level == 0 && tiff_compression != COMPRESSION_LZW && tiff_compression != COMPRESSION_NONE) {
			fprintf(stderr, "TIFF compression level must be at least 1\n");
			exit(EXIT_FAILURE);
		}
	}
	if (writeworldfile && outfile == NULL) {
		fprintf(stderr, "Can't write a worldfile when writing to stdout\n");
		writeworldfile = 0;
	}

	if (cache_dir != NULL) {
		if (make_dirs_recursive(cache_dir) != 0) {
			fprintf(stderr, "Invalid cache directory '%s': %s\n", cache_dir, strerror(errno));
			exit(EXIT_FAILURE);
		}
	}

	int nurls = argc - (optind + 5);
	struct url_template *templates = xmalloc((size_t) nurls * sizeof(struct url_template));
	size_t maxurl = 1;
	for (int i = 0; i < nurls; i++) {
		template_parse(&templates[i], argv[optind + 5 + i]);
		if (templates[i].maxlen > maxurl) {
			maxurl = templates[i].maxlen;
		}
	}

	uint64_t x1, y1, x2, y2;
	const uint64_t world_max = (1ULL << WORLD_BITS) - 1;
	int shift = WORLD_BITS - zoom;
	int pshift = shift - 8;

	if (centered) {
		uint64_t cx, cy;
		latlon2tile(minlat, minlon, WORLD_BITS, &cx, &cy);

		int width_arg = atoi(argv[optind + 2]);
		int height_arg = atoi(argv[optind + 3]);
		if (width_arg <= 0 || height_arg <= 0 || width_arg > MAX_DIMENSION || height_arg > MAX_DIMENSION) {
			fprintf(stderr, "Width/height out of range: %d %d\n", width_arg, height_arg);
			exit(EXIT_FAILURE);
		}

		uint64_t hw = ((uint64_t) width_arg << pshift) / 2;
		uint64_t hh = ((uint64_t) height_arg << pshift) / 2;

		x1 = cx > hw ? cx - hw : 0;
		y1 = cy > hh ? cy - hh : 0;
		x2 = world_max - cx > hw ? cx + hw : world_max;
		y2 = world_max - cy > hh ? cy + hh : world_max;

		tile2latlon(x1, y1, WORLD_BITS, &maxlat, &minlon);
		tile2latlon(x2, y2, WORLD_BITS, &minlat, &maxlon);
	} else {
		latlon2tile(maxlat, minlon, WORLD_BITS, &x1, &y1);
		latlon2tile(minlat, maxlon, WORLD_BITS, &x2, &y2);
	}

	unsigned int tx1 = (unsigned int) (x1 >> shift);
	unsigned int ty1 = (unsigned int) (y1 >> shift);
	unsigned int tx2 = (unsigned int) (x2 >> shift);
	unsigned int ty2 = (unsigned int) (y2 >> shift);

	double miny, minx, maxy, maxx;
	projectlatlon(minlat, minlon, &minx, &miny);
	projectlatlon(maxlat, maxlon, &maxx, &maxy);

	fprintf(stderr, "==Geodetic Bounds  (EPSG:4326): %.17g,%.17g to %.17g,%.17g\n", minlat, minlon, maxlat, maxlon);
	fprintf(stderr, "==Projected Bounds (EPSG:3857): %.17g,%.17g to %.17g,%.17g\n", miny, minx, maxy, maxx);
	fprintf(stderr, "==Zoom Level: %d\n", zoom);
	fprintf(stderr, "==Upper Left Tile: x:%u y:%u\n", tx1, ty1);
	fprintf(stderr, "==Lower Right Tile: x:%u y:%u\n", tx2, ty2);

	int xa = (int) (((x1 >> pshift) & 0xFF) * (uint64_t) tilesize / 256);
	int ya = (int) (((y1 >> pshift) & 0xFF) * (uint64_t) tilesize / 256);

	// Overflow-safe dimension computation
	if (x2 < x1 || y2 < y1) {
		fprintf(stderr, "Empty area: check that the bounding box is minlat minlon maxlat maxlon\n");
		exit(EXIT_FAILURE);
	}
	uint64_t dx_px = (x2 >> pshift) - (x1 >> pshift);
	uint64_t dy_px = (y2 >> pshift) - (y1 >> pshift);
	if (dx_px > (uint64_t) MAX_DIMENSION * 256 / (uint64_t) tilesize ||
	    dy_px > (uint64_t) MAX_DIMENSION * 256 / (uint64_t) tilesize) {
		fprintf(stderr, "Raster dimensions out of range (max %d)\n", MAX_DIMENSION);
		exit(EXIT_FAILURE);
	}
	int width = (int) (dx_px * (uint64_t) tilesize / 256);
	int height = (int) (dy_px * (uint64_t) tilesize / 256);
	fprintf(stderr, "==Raster Size: %dx%d\n", width, height);

	if (width <= 0 || height <= 0) {
		fprintf(stderr, "Empty area: check that the bounding box is minlat minlon maxlat maxlon\n");
		exit(EXIT_FAILURE);
	}

	double px = (maxx - minx) / width;
	double py = fabs(maxy - miny) / height;
	fprintf(stderr, "==Pixel Size: x:%.17g y:%.17g\n", px, py);

	if (threads == 0) {
		long ncpu = sysconf(_SC_NPROCESSORS_ONLN);
		threads = ncpu < 1 ? 1 : (ncpu > 256 ? 256 : (int) ncpu);
	}

	init_alpha_recip();

	struct pipeline p;
	memset(&p, 0, sizeof(p));
	p.width = width;
	p.height = height;
	p.tilesize = tilesize;
	p.zoom = zoom;
	p.tx1 = tx1;
	p.ty1 = ty1;
	p.ntx = tx2 - tx1 + 1;
	p.nty = ty2 - ty1 + 1;
	p.xa = xa;
	p.ya = ya;
	p.nurls = nurls;
	p.templates = templates;
	p.maxurl = maxurl;
	p.cache_dir = cache_dir;
	p.outfmt = outfmt;
	p.outfile = outfile;
	p.compress_level = compress_level;
	p.tiff_compression = tiff_compression;
	p.channel_mode = channel_mode;
	p.px = px;
	p.py = py;
	p.minx = minx;
	p.maxy = maxy;
	p.threads = threads;
	p.nbands = (height + BAND_HEIGHT - 1) / BAND_HEIGHT;

	int min_window = (tilesize + BAND_HEIGHT - 1) / BAND_HEIGHT + 2;
	int target_window = min_window < 4 ? 4 : min_window;
	// Keep multiple rows in flight so parallel downloads & 32-core decode stay saturated
	if (p.ntx < (unsigned int) (parallel + threads)) {
		int extra = (parallel + threads + (int) p.ntx - 1) / (int) p.ntx + 1;
		if (extra > target_window) target_window = extra;
		if (target_window > 16) target_window = 16;
	}
	if (target_window > p.nbands) target_window = p.nbands;
	p.window_size = target_window;

	pthread_mutex_init(&p.band_lock, NULL);
	pthread_cond_init(&p.band_ready_cond, NULL);
	pthread_mutex_init(&p.log_lock, NULL);
	pthread_mutex_init(&p.err_lock, NULL);
	atomic_init(&p.done_tiles, 0);
	atomic_init(&p.fatal_error, 0);
	p.total_tiles = (long long) p.ntx * (long long) p.nty * (long long) nurls;

	p.bands = xcalloc((size_t) p.window_size, sizeof(struct band));
	size_t band_bytes = (size_t) width * BAND_HEIGHT * 4;
	for (int i = 0; i < p.window_size; i++) {
		if (posix_memalign((void **) &p.bands[i].buf, 4096, band_bytes) != 0) {
			fprintf(stderr, "Out of memory allocating band buffer (%zu bytes)\n", band_bytes);
			exit(EXIT_FAILURE);
		}
#ifdef MADV_HUGEPAGE
		if (band_bytes >= 2 * 1024 * 1024) {
			madvise(p.bands[i].buf, band_bytes, MADV_HUGEPAGE);
		}
#endif
		band_prepare(&p, &p.bands[i], i);
	}
	p.next_write_band = 0;
	p.window_tail_band = p.window_size;

	wq_init(&p.wq, (size_t) (parallel * 2 + threads * 4));
	frq_init(&p.frq, (size_t) (parallel * 2 + threads * 4));

	curl_global_init(CURL_GLOBAL_DEFAULT);
	p.multi = curl_multi_init();
	if (p.multi == NULL) {
		fprintf(stderr, "Curl won't start\n");
		exit(EXIT_FAILURE);
	}
	curl_multi_setopt(p.multi, CURLMOPT_PIPELINING, CURLPIPE_MULTIPLEX);

	struct worker *workers = xcalloc((size_t) threads, sizeof(struct worker));
	int deflate_lvl = (outfmt == OUTFMT_GEOTIFF && tiff_compression == COMPRESSION_ADOBE_DEFLATE && compress_level >= 1) ? compress_level : 6;
	for (int i = 0; i < threads; i++) {
		struct worker *w = &workers[i];
		w->id = i;
		w->p = &p;
		w->tile = xmalloc((size_t) tilesize * (size_t) tilesize * 4);
		w->rows = xmalloc((size_t) tilesize * sizeof(JSAMPROW));
		if (outfmt == OUTFMT_GEOTIFF) {
			w->tiff_raw_tb = xmalloc((size_t) TIFF_TILE * TIFF_TILE * 4);
			if (tiff_compression == COMPRESSION_ADOBE_DEFLATE) {
				w->deflate_comp = libdeflate_alloc_compressor(deflate_lvl);
			} else if (tiff_compression == COMPRESSION_ZSTD) {
				w->zstd_ctx = ZSTD_createCCtx();
			}
		}
		if (pthread_create(&w->thread, NULL, worker_main, w) != 0) {
			fprintf(stderr, "Can't start worker thread\n");
			exit(EXIT_FAILURE);
		}
	}

	pthread_t writer_thread;
	if (pthread_create(&writer_thread, NULL, writer_main, &p) != 0) {
		fprintf(stderr, "Can't start writer thread\n");
		exit(EXIT_FAILURE);
	}

	run_fetcher(&p, parallel, retries, retry_delay, socks5_hostname);

	pthread_join(writer_thread, NULL);

	wq_shutdown(&p.wq);
	for (int i = 0; i < threads; i++) {
		pthread_join(workers[i].thread, NULL);
		free(workers[i].tile);
		free(workers[i].rows);
		free(workers[i].tiff_raw_tb);
		free(workers[i].png_filt_buf);
		if (workers[i].deflate_comp) libdeflate_free_compressor(workers[i].deflate_comp);
		if (workers[i].zstd_ctx) ZSTD_freeCCtx(workers[i].zstd_ctx);
	}
	free(workers);

	curl_multi_cleanup(p.multi);
	curl_global_cleanup();
	pool_drain();

	for (int i = 0; i < p.window_size; i++) {
		free(p.bands[i].buf);
	}
	free(p.bands);
	wq_destroy(&p.wq);
	frq_destroy(&p.frq);
	pthread_mutex_destroy(&p.band_lock);
	pthread_cond_destroy(&p.band_ready_cond);
	pthread_mutex_destroy(&p.log_lock);
	pthread_mutex_destroy(&p.err_lock);
	for (int i = 0; i < nurls; i++) {
		free(templates[i].segments);
	}
	free(templates);

	if (atomic_load(&p.fatal_error)) {
		fprintf(stderr, "%s\n", p.fatal_msg);
		return EXIT_FAILURE;
	}

	fprintf(stderr, "==Output Channels: %s\n", p.final_spp == 3 ? "RGB (fully opaque)" : "RGBA");
	if (outfmt == OUTFMT_PNG) {
		fprintf(stderr, "Output PNG: %s\n", outfile ? outfile : "stdout");
	} else {
		fprintf(stderr, "Output TIFF: %s\n", outfile);
	}

	if (writeworldfile) {
		write_worldfile(outfile, outfmt, px, py, minx, maxy);
	}

	return 0;
}
