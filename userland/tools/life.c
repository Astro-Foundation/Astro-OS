/* life: Conway's Game of Life on the AstroOS framebuffer.
 *   life           4x4 pixel cells
 *   life N         N-pixel cells (1..16)
 * One cell = one source pixel; the grid is handed to the kernel with a single
 * GRAPHICS_BLIT_SCALED per frame, so the speed you see is mostly the blit + PRESENT.
 * Set the speed to "max" and read the fps in the HUD to benchmark them.
 *
 * Keys: space pause | r random | c clear | up/down speed | h toggle HUD | Esc/q quit
 * Colours: white = newborn, green = alive, dim blue = just died. */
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

#define K_C     0x06
#define K_H     0x0b
#define K_Q     0x14
#define K_R     0x15
#define K_ESC   0x29
#define K_SPACE 0x2c
#define K_DOWN  0x51
#define K_UP    0x52

#define COL_ALIVE 0x0040e060
#define COL_BORN  0x00ffffff
#define COL_TRAIL 0x00101c40

struct key_event { uint8_t usage, pressed, modifiers, reserved; };

static volatile sig_atomic_t stop;
static int in_gfx, has_focus;

static uint8_t *cur, *nxt;
static uint32_t *pix;
static int gw, gh;
static unsigned long gen;
static uint32_t rng = 2463534242u;

static void on_sig(int s) { (void)s; stop = 1; }

static void cleanup(void) {
    if (in_gfx)    { syscall(SYS_GRAPHICS, (long)G_EXIT, 0L, 0L, 0L, 0L, 0L); in_gfx = 0; }
    if (has_focus) { syscall(SYS_KEYBOARD_FOCUS, 0L); has_focus = 0; }
}

static long now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1000L + ts.tv_nsec / 1000000L;
}

static uint32_t rnd(void) { rng ^= rng << 13; rng ^= rng >> 17; rng ^= rng << 5; return rng; }

static void randomize(void) {
    for (long i = 0; i < (long)gw * gh; i++) cur[i] = (rnd() & 3) == 0;
    gen = 0;
}

static void paint(void) {
    for (long i = 0; i < (long)gw * gh; i++) pix[i] = cur[i] ? COL_ALIVE : 0;
}

static void step(void) {
    for (int y = 0; y < gh; y++) {
        const uint8_t *a = cur + (size_t)(y ? y - 1 : gh - 1) * gw;
        const uint8_t *b = cur + (size_t)y * gw;
        const uint8_t *c = cur + (size_t)(y + 1 == gh ? 0 : y + 1) * gw;
        uint8_t *o = nxt + (size_t)y * gw;
        uint32_t *p = pix + (size_t)y * gw;
        for (int x = 0; x < gw; x++) {
            int l = x ? x - 1 : gw - 1, r = x + 1 == gw ? 0 : x + 1;
            int n = a[l] + a[x] + a[r] + b[l] + b[r] + c[l] + c[x] + c[r];
            uint8_t was = b[x], is = (n == 3) || (was && n == 2);
            o[x] = is;
            p[x] = is ? (was ? COL_ALIVE : COL_BORN) : (was ? COL_TRAIL : 0);
        }
    }
    uint8_t *t = cur; cur = nxt; nxt = t;
    gen++;
}

static const int fps_levels[] = {2, 5, 10, 20, 30, 60, 0};   /* 0 = as fast as possible */
#define N_LEVELS ((int)(sizeof fps_levels / sizeof fps_levels[0]))

int main(int argc, char **argv) {
    int cell = 4, level = 4, paused = 0, hud = 1, dirty = 1;
    uint32_t dims[2] = {0, 0};
    double fps = 0;
    long fps_t = 0;
    int fps_frames = 0;

    if (argc > 1) {
        cell = atoi(argv[1]);
        if (cell < 1 || cell > 16) { fprintf(stderr, "usage: life [cell-size 1-16]\n"); return 2; }
    }

    atexit(cleanup);
    signal(SIGINT, on_sig);
    signal(SIGTERM, on_sig);

    if (syscall(SYS_KEYBOARD_FOCUS, 1L) == 0) has_focus = 1;
    if (syscall(SYS_GRAPHICS, (long)G_ENTER, (long)dims, 0L, 0L, 0L, 0L) < 0) {
        perror("life: cannot enter graphics mode");
        return 1;
    }
    in_gfx = 1;

    while ((size_t)(dims[0] / cell) * (dims[1] / cell) > 2000000UL) cell++;   /* kernel pixel cap */
    gw = dims[0] / cell;
    gh = dims[1] / cell;
    if (gw < 3 || gh < 3) { cleanup(); fprintf(stderr, "life: screen too small\n"); return 1; }

    cur = calloc((size_t)gw * gh, 1);
    nxt = calloc((size_t)gw * gh, 1);
    pix = calloc((size_t)gw * gh, 4);
    if (!cur || !nxt || !pix) { cleanup(); fprintf(stderr, "life: out of memory\n"); return 1; }

    rng ^= (uint32_t)time(NULL) * 2654435761u;
    if (!rng) rng = 1;
    syscall(SYS_GRAPHICS, (long)G_FILL, 0L, 0L, (long)dims[0], (long)dims[1], 0L);
    randomize();
    paint();
    fps_t = now_ms();

    while (!stop) {
        struct key_event ev;
        while (syscall(SYS_KEYBOARD_EVENT, (long)&ev) == 1) {
            if (!ev.pressed) continue;
            switch (ev.usage) {
            case K_ESC: case K_Q: stop = 1; break;
            case K_SPACE: paused = !paused; dirty = 1; break;
            case K_R: randomize(); paint(); dirty = 1; break;
            case K_C: memset(cur, 0, (size_t)gw * gh); gen = 0; paint(); dirty = 1; break;
            case K_H: hud = !hud; dirty = 1; break;
            case K_UP:   if (level < N_LEVELS - 1) level++; dirty = 1; break;
            case K_DOWN: if (level > 0) level--; dirty = 1; break;
            }
        }
        if (stop) break;

        long t0 = now_ms();
        if (!paused) step();
        else if (!dirty) { usleep(20000); continue; }
        dirty = 0;

        if (syscall(SYS_GRAPHICS, (long)G_BLIT, (long)gw, (long)gh, (long)pix, (long)((size_t)gw * gh * 4), 0L) < 0) {
            cleanup();
            fprintf(stderr, "life: blit failed\n");
            return 1;
        }
        if (hud) {
            char buf[200];
            snprintf(buf, sizeof buf, "gen %lu  %.1f fps  target %s  grid %dx%d  %s",
                     gen, fps, fps_levels[level] ? "limited" : "max", gw, gh, paused ? "PAUSED" : "");
            syscall(SYS_GRAPHICS, (long)G_TEXT, 8L, 8L, 0xffffffL, (long)buf, (long)strlen(buf));
            const char *keys = "space pause  r random  c clear  up/down speed  h hud  esc quit";
            syscall(SYS_GRAPHICS, (long)G_TEXT, 8L, 28L, 0xa0a0a0L, (long)keys, (long)strlen(keys));
        }
        syscall(SYS_GRAPHICS, (long)G_PRESENT, 1L, 0L, 0L, 0L, 0L);

        fps_frames++;
        long t1 = now_ms();
        if (t1 - fps_t >= 500) {
            fps = fps_frames * 1000.0 / (t1 - fps_t);
            fps_frames = 0;
            fps_t = t1;
        }
        if (fps_levels[level] && !paused) {
            long budget = 1000 / fps_levels[level], used = t1 - t0;
            if (used < budget) usleep((useconds_t)((budget - used) * 1000));
        }
    }

    cleanup();
    return 0;
}
