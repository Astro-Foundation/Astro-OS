/* imgview: show a BMP on the AstroOS framebuffer.
 *   imgview                    show /etc/image.bmp
 *   imgview FILE.bmp           show FILE.bmp
 *   imgview -t SECONDS FILE    leave automatically after SECONDS
 *   imgview -i FILE            only print the image info, do not touch the screen
 * Leave with Esc, q, Enter or Space (or Ctrl-C / SIGTERM).
 *
 * Supports uncompressed BMP: 8-bit palette, 24-bit, and 32-bit (BI_RGB or
 * BI_BITFIELDS), bottom-up or top-down. The image is scaled to fit the screen
 * by the kernel (GRAPHICS_BLIT_SCALED keeps the aspect ratio and centres it).
 * Images over the kernel's pixel cap (2,097,152) are shrunk while loading.
 *
 * Uses SYS_GRAPHICS (9021):
 *   ENTER(0)       a1 = ptr to two u32 {width, height}
 *   FILL_RECT(1)   a1=x a2=y a3=w a4=h a5=0x00RRGGBB
 *   BLIT_SCALED(6) a1=w a2=h a3=ptr a4=byte length (w*h*4), pixels 0x00RRGGBB
 *   PRESENT(3)     a1=1 hides the mouse cursor
 *   EXIT(4)
 * and SYS_KEYBOARD_FOCUS (9036) / SYS_KEYBOARD_EVENT (9035) for raw key events
 * (USB HID usage codes). */
#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <sys/syscall.h>

#define SYS_GRAPHICS       9021
#define SYS_KEYBOARD_EVENT 9035
#define SYS_KEYBOARD_FOCUS 9036

#define GRAPHICS_ENTER       0
#define GRAPHICS_FILL_RECT   1
#define GRAPHICS_PRESENT     3
#define GRAPHICS_EXIT        4
#define GRAPHICS_BLIT_SCALED 6

#define MAX_PIXELS     2097152UL            /* kernel GRAPHICS_MAX_IMAGE_PIXELS */
#define MAX_FILE_BYTES (96UL * 1024 * 1024)
#define DEFAULT_IMAGE  "/etc/image.bmp"

/* HID usage ids */
#define KEY_Q      0x14
#define KEY_ENTER  0x28
#define KEY_ESC    0x29
#define KEY_SPACE  0x2c

struct key_event { uint8_t usage, pressed, modifiers, reserved; };

static volatile sig_atomic_t stop;
static int in_graphics, have_focus;

static void on_signal(int sig) { (void)sig; stop = 1; }

static void gfx_cleanup(void) {
    if (in_graphics) { syscall(SYS_GRAPHICS, (long)GRAPHICS_EXIT, 0L, 0L, 0L, 0L, 0L); in_graphics = 0; }
    if (have_focus)  { syscall(SYS_KEYBOARD_FOCUS, 0L); have_focus = 0; }
}

static uint32_t le16(const uint8_t *p) { return p[0] | (p[1] << 8); }
static uint32_t le32(const uint8_t *p) { return p[0] | (p[1] << 8) | (p[2] << 16) | ((uint32_t)p[3] << 24); }

static uint8_t *read_file(const char *path, size_t *len) {
    FILE *f = fopen(path, "rb");
    if (!f) { fprintf(stderr, "imgview: %s: %s\n", path, strerror(errno)); return NULL; }
    size_t cap = 1 << 20, n = 0;
    uint8_t *buf = malloc(cap);
    if (!buf) { fclose(f); fprintf(stderr, "imgview: out of memory\n"); return NULL; }
    for (;;) {
        if (n == cap) {
            if (cap >= MAX_FILE_BYTES) { fprintf(stderr, "imgview: file too large\n"); free(buf); fclose(f); return NULL; }
            cap *= 2;
            uint8_t *nb = realloc(buf, cap);
            if (!nb) { fprintf(stderr, "imgview: out of memory\n"); free(buf); fclose(f); return NULL; }
            buf = nb;
        }
        size_t got = fread(buf + n, 1, cap - n, f);
        if (got == 0) break;
        n += got;
    }
    if (ferror(f)) { fprintf(stderr, "imgview: %s: read error\n", path); free(buf); fclose(f); return NULL; }
    fclose(f);
    *len = n;
    return buf;
}

/* Position of the lowest set bit run of a channel mask -> shift and bit count. */
static void mask_info(uint32_t mask, int *shift, int *bits) {
    int s = 0, b = 0;
    if (!mask) { *shift = 0; *bits = 0; return; }
    while (!(mask & 1)) { mask >>= 1; s++; }
    while (mask & 1)    { mask >>= 1; b++; }
    *shift = s; *bits = b;
}

static uint32_t extract(uint32_t px, uint32_t mask) {
    int s, b;
    mask_info(mask, &s, &b);
    if (!b) return 0;
    uint32_t v = (px & mask) >> s;
    if (b == 8) return v;
    if (b > 8)  return v >> (b - 8);
    return (v * 255) / ((1u << b) - 1);
}

/* Decode a BMP into 0x00RRGGBB pixels. On success *out is malloc'd; width/height are
 * the stored image size and *step is the downscale factor applied (1 = none). */
static int decode_bmp(const uint8_t *d, size_t len, uint32_t **out,
                      unsigned *out_w, unsigned *out_h, unsigned *src_w, unsigned *src_h,
                      unsigned *bpp_out, unsigned *step_out) {
    if (len < 26 || d[0] != 'B' || d[1] != 'M') { fprintf(stderr, "imgview: not a BMP file\n"); return -1; }
    uint32_t data_off = le32(d + 10);
    uint32_t hdr = le32(d + 14);
    if (hdr < 12 || 14 + (size_t)hdr > len) { fprintf(stderr, "imgview: bad BMP header\n"); return -1; }

    long w, h;
    unsigned bpp, comp = 0, colors = 0;
    if (hdr == 12) {                         /* BITMAPCOREHEADER */
        w = le16(d + 18); h = le16(d + 20); bpp = le16(d + 24);
    } else {
        w = (int32_t)le32(d + 18); h = (int32_t)le32(d + 22); bpp = le16(d + 28);
        comp = le32(d + 30); colors = le32(d + 46);
    }
    int top_down = 0;
    if (h < 0) { top_down = 1; h = -h; }
    if (w <= 0 || h <= 0 || w > 65535 || h > 65535) { fprintf(stderr, "imgview: bad BMP size %ldx%ld\n", w, h); return -1; }
    if (bpp != 8 && bpp != 24 && bpp != 32) { fprintf(stderr, "imgview: unsupported depth %u-bit (use 8, 24 or 32)\n", bpp); return -1; }
    if (comp != 0 && !(comp == 3 && bpp == 32)) { fprintf(stderr, "imgview: compressed BMP (type %u) is not supported\n", comp); return -1; }

    uint32_t rmask = 0x00ff0000, gmask = 0x0000ff00, bmask = 0x000000ff;
    if (comp == 3) {
        size_t mo = 14 + 40;                  /* masks sit right after BITMAPINFOHEADER (inside V4/V5 too) */
        if (mo + 12 > len) { fprintf(stderr, "imgview: truncated BMP masks\n"); return -1; }
        rmask = le32(d + mo); gmask = le32(d + mo + 4); bmask = le32(d + mo + 8);
    }

    uint32_t palette[256];
    if (bpp == 8) {
        unsigned n = colors ? colors : 256;
        if (n > 256) n = 256;
        size_t po = 14 + hdr, ent = (hdr == 12) ? 3 : 4;
        if (po + (size_t)n * ent > len) { fprintf(stderr, "imgview: truncated palette\n"); return -1; }
        for (unsigned i = 0; i < 256; i++) palette[i] = 0;
        for (unsigned i = 0; i < n; i++) {
            const uint8_t *e = d + po + i * ent;   /* B G R [pad] */
            palette[i] = ((uint32_t)e[2] << 16) | ((uint32_t)e[1] << 8) | e[0];
        }
    }

    size_t stride = (((size_t)w * bpp + 31) / 32) * 4;
    if (data_off > len || stride * (size_t)h > len - data_off) { fprintf(stderr, "imgview: truncated pixel data\n"); return -1; }

    unsigned step = 1;
    while (((size_t)((w + step - 1) / step)) * ((h + step - 1) / step) > MAX_PIXELS) step++;
    unsigned ow = (w + step - 1) / step, oh = (h + step - 1) / step;

    uint32_t *px = malloc((size_t)ow * oh * 4);
    if (!px) { fprintf(stderr, "imgview: out of memory\n"); return -1; }

    for (unsigned oy = 0; oy < oh; oy++) {
        unsigned sy = oy * step;
        size_t row = top_down ? sy : (size_t)(h - 1 - sy);
        const uint8_t *src = d + data_off + row * stride;
        for (unsigned ox = 0; ox < ow; ox++) {
            unsigned sx = ox * step;
            uint32_t c;
            if (bpp == 24) {
                const uint8_t *p = src + (size_t)sx * 3;
                c = ((uint32_t)p[2] << 16) | ((uint32_t)p[1] << 8) | p[0];
            } else if (bpp == 32) {
                uint32_t v = le32(src + (size_t)sx * 4);
                if (comp == 3) c = (extract(v, rmask) << 16) | (extract(v, gmask) << 8) | extract(v, bmask);
                else           c = v & 0x00ffffff;
            } else {
                c = palette[src[sx]];
            }
            px[(size_t)oy * ow + ox] = c;
        }
    }
    *out = px; *out_w = ow; *out_h = oh; *src_w = (unsigned)w; *src_h = (unsigned)h;
    *bpp_out = bpp; *step_out = step;
    return 0;
}

static int usage(void) {
    fprintf(stderr, "usage: imgview [-t SECONDS] [-i] [FILE.bmp]   (default: %s)\n", DEFAULT_IMAGE);
    return 2;
}

int main(int argc, char **argv) {
    const char *path = DEFAULT_IMAGE;
    long timeout = 0;
    int info_only = 0, i;

    for (i = 1; i < argc; i++) {
        if (!strcmp(argv[i], "-i")) info_only = 1;
        else if (!strcmp(argv[i], "-t") && i + 1 < argc) { timeout = atol(argv[++i]); if (timeout < 0) timeout = 0; }
        else if (argv[i][0] == '-' && argv[i][1]) return usage();
        else path = argv[i];
    }

    size_t len;
    uint8_t *file = read_file(path, &len);
    if (!file) return 1;

    uint32_t *pixels;
    unsigned w, h, sw, sh, bpp, step;
    if (decode_bmp(file, len, &pixels, &w, &h, &sw, &sh, &bpp, &step) < 0) { free(file); return 1; }
    free(file);

    if (info_only) {
        printf("%s: %ux%u, %u-bit", path, sw, sh, bpp);
        if (step > 1) printf(", shrunk 1/%u to %ux%u to fit the kernel limit", step, w, h);
        printf("\n");
        free(pixels);
        return 0;
    }

    uint32_t dims[2] = {0, 0};
    atexit(gfx_cleanup);
    signal(SIGINT, on_signal);
    signal(SIGTERM, on_signal);

    if (syscall(SYS_KEYBOARD_FOCUS, 1L) == 0) have_focus = 1;
    else fprintf(stderr, "imgview: warning: could not claim the keyboard (%s); use -t or Ctrl-C\n", strerror(errno));

    if (syscall(SYS_GRAPHICS, (long)GRAPHICS_ENTER, (long)dims, 0L, 0L, 0L, 0L) < 0) {
        fprintf(stderr, "imgview: cannot enter graphics mode: %s\n", strerror(errno));
        free(pixels);
        return 1;
    }
    in_graphics = 1;

    syscall(SYS_GRAPHICS, (long)GRAPHICS_FILL_RECT, 0L, 0L, (long)dims[0], (long)dims[1], 0L);
    if (syscall(SYS_GRAPHICS, (long)GRAPHICS_BLIT_SCALED, (long)w, (long)h, (long)pixels,
                (long)((size_t)w * h * 4), 0L) < 0) {
        int e = errno;
        gfx_cleanup();
        fprintf(stderr, "imgview: draw failed: %s\n", strerror(e));
        free(pixels);
        return 1;
    }
    syscall(SYS_GRAPHICS, (long)GRAPHICS_PRESENT, 1L, 0L, 0L, 0L, 0L);

    time_t start = time(NULL);
    while (!stop) {
        struct key_event ev;
        long r = syscall(SYS_KEYBOARD_EVENT, (long)&ev);
        if (r == 1) {
            if (ev.pressed && (ev.usage == KEY_ESC || ev.usage == KEY_Q ||
                               ev.usage == KEY_ENTER || ev.usage == KEY_SPACE)) break;
            continue;                          /* drain queued events before sleeping */
        }
        if (timeout && time(NULL) - start >= timeout) break;
        usleep(20000);
    }

    gfx_cleanup();
    free(pixels);
    return 0;
}
