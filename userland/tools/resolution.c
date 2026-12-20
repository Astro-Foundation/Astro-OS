/* resolution: change the AstroOS display mode at runtime.
 *   resolution 1280x720
 *   resolution 1024 768
 * Uses SYS_GRAPHICS (9021) / GRAPHICS_SET_MODE (7); the kernel resizes the console
 * and sends SIGWINCH to the foreground process group. */
#define _GNU_SOURCE
#include <ctype.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/ioctl.h>
#include <sys/syscall.h>

#define SYS_GRAPHICS 9021
#define GRAPHICS_SET_MODE 7

static int usage(const char *me) {
    fprintf(stderr, "usage: %s WIDTHxHEIGHT   (e.g. %s 1280x720)\n", me, me);
    return 2;
}

static int parse_u32(const char *s, char **end, unsigned long *out) {
    if (!isdigit((unsigned char)*s)) return 0;
    errno = 0;
    unsigned long v = strtoul(s, end, 10);
    if (errno || v == 0 || v > 0xffffffffUL) return 0;
    *out = v;
    return 1;
}

int main(int argc, char **argv) {
    unsigned long w, h;
    char *p;

    if (argc == 2) {
        /* "1280x720" or "1280X720" */
        if (!parse_u32(argv[1], &p, &w) || (*p != 'x' && *p != 'X')
            || !parse_u32(p + 1, &p, &h) || *p) return usage(argv[0]);
    } else if (argc == 3) {
        if (!parse_u32(argv[1], &p, &w) || *p || !parse_u32(argv[2], &p, &h) || *p)
            return usage(argv[0]);
    } else {
        return usage(argv[0]);
    }

    if (w % 8) {
        fprintf(stderr, "resolution: width must be a multiple of 8 (got %lu)\n", w);
        return 1;
    }

    if (syscall(SYS_GRAPHICS, (long)GRAPHICS_SET_MODE, (long)w, (long)h, 0L, 0L, 0L) < 0) {
        switch (errno) {
        case ENODEV: fprintf(stderr, "resolution: no display driver that supports mode switching\n"); break;
        case EBUSY:  fprintf(stderr, "resolution: a program is using the screen; exit it first\n"); break;
        case EINVAL: fprintf(stderr, "resolution: %lux%lu is outside the range the display supports\n", w, h); break;
        case ENOMEM: fprintf(stderr, "resolution: out of memory for the new mode\n"); break;
        default:     fprintf(stderr, "resolution: mode %lux%lu rejected by the driver (%s)\n", w, h, strerror(errno)); break;
        }
        return 1;
    }

    struct winsize ws;
    if (ioctl(0, TIOCGWINSZ, &ws) == 0)
        printf("resolution: now %lux%lu (%u columns x %u rows)\n", w, h, ws.ws_col, ws.ws_row);
    else
        printf("resolution: now %lux%lu\n", w, h);
    return 0;
}
