/* mandelbrot: interactive Mandelbrot explorer for the AstroOS framebuffer.
 *   mandelbrot
 * Renders at a fraction of the screen resolution and lets the kernel scale it up
 * with GRAPHICS_BLIT_SCALED. The HUD shows how long the last frame spent in the
 * software renderer (FPU + scheduler), in the blit syscall, and in PRESENT.
 *
 * Keys (hold them for smooth movement):
 *   arrows       pan
 *   + / = / z    zoom in        - / x   zoom out
 *   PgUp / PgDn  double / halve the iteration limit
 *   1 2 3 4      render resolution 1/8, 1/4, 1/2, full
 *   r reset | h toggle HUD | Esc/q quit */
#define _GNU_SOURCE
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

#define G_ENTER   0
#define G_FILL    1
#define G_TEXT    2
#define G_PRESENT 3
#define G_EXIT    4
#define G_BLIT    6

#define K_H      0x0b
#define K_Q      0x14
#define K_R      0x15
#define K_X      0x1b
#define K_Z      0x1d
#define K_1      0x1e
#define K_4      0x21
#define K_ESC    0x29
#define K_MINUS  0x2d
#define K_EQUALS 0x2e
#define K_PGUP   0x4b
#define K_PGDN   0x4e
#define K_RIGHT  0x4f
#define K_LEFT   0x50
#define K_DOWN   0x51
#define K_UP     0x52
#define K_KPMINUS 0x56
#define K_KPPLUS  0x57

struct key_event { uint8_t usage, pressed, modifiers, reserved; };

static volatile sig_atomic_t stop;
static int in_gfx, has_focus;
static uint8_t held[256];

static int W, H, rw, rh, divisor = 4;
static uint32_t *pix;
static uint32_t pal[256];

static double cx = -0.5, cy = 0.0, view_w = 3.5;
static int maxit = 128;

static void on_sig(int s) { (void)s; stop = 1; }

static void cleanup(void) {
    if (in_gfx)    { syscall(SYS_GRAPHICS, (long)G_EXIT, 0L, 0L, 0L, 0L, 0L); in_gfx = 0; }
    if (has_focus) { syscall(SYS_KEYBOARD_FOCUS, 0L); has_focus = 0; }
}

static long now_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000000L + ts.tv_nsec / 1000L;
}

static unsigned tri(unsigned x) { x &= 511; return x < 256 ? x : 511 - x; }

static void make_palette(void) {
    for (unsigned i = 0; i < 256; i++)
        pal[i] = (tri(i * 7) << 16) | (tri(i * 5 + 85) << 8) | tri(i * 3 + 170);
}

static int resize(int div) {
    free(pix);
    divisor = div;
    rw = W / div; rh = H / div;
    if (rw < 1) rw = 1;
    if (rh < 1) rh = 1;
    pix = malloc((size_t)rw * rh * 4);
    return pix != NULL;
}

static void render(void) {
    double step = view_w / rw;
    double x0 = cx - view_w / 2.0, y0 = cy - step * rh / 2.0;
    for (int y = 0; y < rh; y++) {
        double im = y0 + y * step;
        uint32_t *row = pix + (size_t)y * rw;
        for (int x = 0; x < rw; x++) {
            double re = x0 + x * step;
            int i = 0;
            double q = (re - 0.25) * (re - 0.25) + im * im;
            if (q * (q + (re - 0.25)) < 0.25 * im * im) i = maxit;            /* main cardioid */
            else if ((re + 1.0) * (re + 1.0) + im * im < 0.0625) i = maxit;   /* period-2 bulb */
            else {
                double zr = 0, zi = 0, zr2 = 0, zi2 = 0;
                while (i < maxit && zr2 + zi2 <= 4.0) {
                    zi = 2.0 * zr * zi + im;
                    zr = zr2 - zi2 + re;
                    zr2 = zr * zr;
                    zi2 = zi * zi;
                    i++;
                }
            }
            row[x] = i >= maxit ? 0 : pal[i & 255];
        }
    }
}

static void reset_view(void) { cx = -0.5; cy = 0.0; view_w = 3.5; maxit = 128; }

int main(void) {
    uint32_t dims[2] = {0, 0};
    int hud = 1, dirty = 1;
    long t_render = 0, t_blit = 0, t_present = 0;

    atexit(cleanup);
    signal(SIGINT, on_sig);
    signal(SIGTERM, on_sig);

    if (syscall(SYS_KEYBOARD_FOCUS, 1L) == 0) has_focus = 1;
    if (syscall(SYS_GRAPHICS, (long)G_ENTER, (long)dims, 0L, 0L, 0L, 0L) < 0) {
        perror("mandelbrot: cannot enter graphics mode");
        return 1;
    }
    in_gfx = 1;
    W = dims[0]; H = dims[1];
    make_palette();
    if (!resize(divisor)) { cleanup(); fprintf(stderr, "mandelbrot: out of memory\n"); return 1; }
    syscall(SYS_GRAPHICS, (long)G_FILL, 0L, 0L, (long)W, (long)H, 0L);

    while (!stop) {
        struct key_event ev;
        while (syscall(SYS_KEYBOARD_EVENT, (long)&ev) == 1) {
            held[ev.usage] = ev.pressed;
            if (!ev.pressed) continue;
            if (ev.usage == K_ESC || ev.usage == K_Q) stop = 1;
            else if (ev.usage == K_R) { reset_view(); dirty = 1; }
            else if (ev.usage == K_H) { hud = !hud; dirty = 1; }
            else if (ev.usage == K_PGUP) { if (maxit < 8192) maxit *= 2; dirty = 1; }
            else if (ev.usage == K_PGDN) { if (maxit > 16) maxit /= 2; dirty = 1; }
            else if (ev.usage >= K_1 && ev.usage <= K_4) {
                static const int divs[] = {8, 4, 2, 1};
                if (!resize(divs[ev.usage - K_1])) { cleanup(); fprintf(stderr, "mandelbrot: out of memory\n"); return 1; }
                dirty = 1;
            }
        }
        if (stop) break;

        if (held[K_LEFT])  { cx -= view_w * 0.03; dirty = 1; }
        if (held[K_RIGHT]) { cx += view_w * 0.03; dirty = 1; }
        if (held[K_UP])    { cy -= view_w * 0.03; dirty = 1; }
        if (held[K_DOWN])  { cy += view_w * 0.03; dirty = 1; }
        if (held[K_EQUALS] || held[K_KPPLUS] || held[K_Z]) { view_w *= 0.95; dirty = 1; }
        if (held[K_MINUS] || held[K_KPMINUS] || held[K_X]) { view_w *= 1.05; dirty = 1; }
        if (view_w < 1e-13) view_w = 1e-13;
        if (view_w > 10.0)  view_w = 10.0;

        if (!dirty) { usleep(10000); continue; }
        dirty = 0;

        long a = now_us();
        render();
        long b = now_us();
        if (syscall(SYS_GRAPHICS, (long)G_BLIT, (long)rw, (long)rh, (long)pix, (long)((size_t)rw * rh * 4), 0L) < 0) {
            cleanup();
            fprintf(stderr, "mandelbrot: blit failed\n");
            return 1;
        }
        long c = now_us();
        t_render = (b - a) / 1000;
        t_blit = (c - b) / 1000;

        if (hud) {
            char buf[240];
            snprintf(buf, sizeof buf, "re %.8f  im %.8f  width %.3e  iter %d  render %dx%d (1/%d)",
                     cx, cy, view_w, maxit, rw, rh, divisor);
            syscall(SYS_GRAPHICS, (long)G_TEXT, 8L, 8L, 0xffffffL, (long)buf, (long)strlen(buf));
            snprintf(buf, sizeof buf, "last frame: render %ld ms  blit %ld ms  present %ld ms",
                     t_render, t_blit, t_present);
            syscall(SYS_GRAPHICS, (long)G_TEXT, 8L, 28L, 0xffff80L, (long)buf, (long)strlen(buf));
            const char *keys = "arrows pan  +/- zoom  pgup/pgdn iter  1-4 resolution  r reset  h hud  esc quit";
            syscall(SYS_GRAPHICS, (long)G_TEXT, 8L, 48L, 0xa0a0a0L, (long)keys, (long)strlen(keys));
        }
        long d = now_us();
        syscall(SYS_GRAPHICS, (long)G_PRESENT, 1L, 0L, 0L, 0L, 0L);
        t_present = (now_us() - d) / 1000;     /* shown on the next frame */
    }

    cleanup();
    free(pix);
    return 0;
}
