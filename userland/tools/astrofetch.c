/* astrofetch: neofetch-style system summary for AstroOS, in plain text with an ASCII logo.
 *   astrofetch        logo + info, with colour
 *   astrofetch -n     no colour (also if NO_COLOR is set or stdout is not a terminal)
 * Reads /proc (uptime, meminfo, cpuinfo, version), /sys/class/net/eth0, uname(),
 * the terminal size, and SYS_KEYBOARD_LAYOUT (9047). Anything missing is skipped. */
#define _GNU_SOURCE
#include <ctype.h>
#include <dirent.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <sys/ioctl.h>
#include <sys/syscall.h>
#include <sys/utsname.h>

#define SYS_KEYBOARD_LAYOUT 9047

/* The AstroOS logo: an "A" with a swoosh and a sparkle. */
static const char *logo[] = {
    "                       @@@@@",
    "                      @@@@@@@",
    "                     @@@@@@@@@",
    "                   @@@@@@@@@@@@",
    "                  @@@@@@@ @@@@@@",
    "                 @@@@@@@   @@@@@@                @",
    "                @@@@@@@     @@@@@@              @@@",
    "               @@@@@@@       @@@@@@@@@@@@       @@@",
    "            @@@@@@@@@@@@@@@@       @             @",
    "   @@@@@@@@@@@@@@              @@@@@@",
    "@@@@@@@@       @@@@@            @@@@@@",
    "@@@@@@@@@   @@@@@@@@            @@@@@@",
    "   @@@@@@@@@@@@@@@@              @@@@@@",
    "        @@@@@@@@@@@@              @@@@@@",
    "         @@@@@@@@@@@@@@@           @@@@@@",
    "        @@@@@@@@@@@@@@@@@@@@@       @@@@@@",
    "       @@@@@@@@       @@@@@@@@@@@    @@@@@@",
    "      @@@@@@@@            @@@@@@@@@@@ @@@@@@",
    "     @@@@@@@@                 @@@@@@@@@@@@@@@",
    "    @@@@@@@@                      @@@@@@@@@@@@",
    "  @@@@@@@@@                           @@@@@@@@",
    " @@@@@@                                   @@",
    NULL
};

static int use_color = 1;
#define RESET (use_color ? "\x1b[0m" : "")
#define BOLD  (use_color ? "\x1b[1m" : "")
#define CYAN  (use_color ? "\x1b[1;36m" : "")
#define WHITE (use_color ? "\x1b[1;37m" : "")

#define MAX_INFO 24
static char info[MAX_INFO][200];
static int ninfo;

static void add(const char *label, const char *fmt, ...) {
    if (ninfo >= MAX_INFO) return;
    char value[150];
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(value, sizeof value, fmt, ap);
    va_end(ap);
    if (label) snprintf(info[ninfo], sizeof info[0], "%s%s%s: %s", CYAN, label, RESET, value);
    else       snprintf(info[ninfo], sizeof info[0], "%s", value);
    ninfo++;
}

static int read_all(const char *path, char *buf, size_t n) {
    FILE *f = fopen(path, "r");
    if (!f) return -1;
    size_t len = fread(buf, 1, n - 1, f);
    fclose(f);
    buf[len] = 0;
    return (int)len;
}

static long kb_of(const char *text, const char *key) {
    const char *p = strstr(text, key);
    return p ? strtol(p + strlen(key), NULL, 10) : -1;
}

static void trim_nl(char *s) { s[strcspn(s, "\r\n")] = 0; }

int main(int argc, char **argv) {
    static char buf[16384];
    struct utsname un;
    int i;

    for (i = 1; i < argc; i++)
        if (!strcmp(argv[i], "-n")) use_color = 0;
        else { fprintf(stderr, "usage: astrofetch [-n]\n"); return 2; }
    if (getenv("NO_COLOR") || !isatty(1)) use_color = 0;

    memset(&un, 0, sizeof un);
    uname(&un);

    /* user@host */
    const char *user = getenv("USER");
    char host[80];
    if (!user || !*user) user = "root";
    if (gethostname(host, sizeof host) != 0 || !*host) snprintf(host, sizeof host, "%s", un.nodename[0] ? un.nodename : "astro");
    char head[200];
    snprintf(head, sizeof head, "%s@%s", user, host);
    add(NULL, "%s%s%s", WHITE, head, RESET);
    {
        char line[200];
        size_t n = strlen(head);
        if (n >= sizeof line) n = sizeof line - 1;
        memset(line, '-', n);
        line[n] = 0;
        add(NULL, "%s", line);
    }

    add("OS", "AstroOS %s", un.machine[0] ? un.machine : "x86_64");
    if (un.release[0]) add("Kernel", "%s", un.release);

    if (read_all("/proc/uptime", buf, sizeof buf) > 0) {
        long s = (long)atof(buf), d = s / 86400, h = s % 86400 / 3600, m = s % 3600 / 60;
        char up[80];
        if (d)      snprintf(up, sizeof up, "%ld day%s, %ld hour%s, %ld min%s", d, d == 1 ? "" : "s", h, h == 1 ? "" : "s", m, m == 1 ? "" : "s");
        else if (h) snprintf(up, sizeof up, "%ld hour%s, %ld min%s", h, h == 1 ? "" : "s", m, m == 1 ? "" : "s");
        else        snprintf(up, sizeof up, "%ld min%s, %ld sec", m, m == 1 ? "" : "s", s % 60);
        add("Uptime", "%s", up);
    }

    DIR *d = opendir("/proc");
    if (d) {
        int procs = 0;
        struct dirent *e;
        while ((e = readdir(d))) {
            const char *p = e->d_name;
            if (!*p) continue;
            while (isdigit((unsigned char)*p)) p++;
            if (!*p) procs++;
        }
        closedir(d);
        add("Processes", "%d", procs);
    }

    const char *shell = getenv("SHELL");
    add("Shell", "%s", shell && *shell ? shell : "/bin/sh");

    struct winsize ws;
    if (ioctl(1, TIOCGWINSZ, &ws) == 0 && ws.ws_col && ws.ws_row)
        add("Terminal", "%ux%u chars", ws.ws_col, ws.ws_row);

    if (read_all("/proc/cpuinfo", buf, sizeof buf) > 0) {
        char model[120] = "unknown";
        char *p = strstr(buf, "model name");
        if (p && (p = strchr(p, ':'))) {
            p++;
            while (*p == ' ' || *p == '\t') p++;
            snprintf(model, sizeof model, "%s", p);
            trim_nl(model);
        }
        int cpus = 0;
        for (p = buf; (p = strstr(p, "processor")); p += 9) cpus++;
        if (cpus > 1) add("CPU", "%s (%d)", model, cpus);
        else          add("CPU", "%s", model);
    }

    if (read_all("/proc/meminfo", buf, sizeof buf) > 0) {
        long total = kb_of(buf, "MemTotal:"), avail = kb_of(buf, "MemAvailable:");
        if (avail < 0) avail = kb_of(buf, "MemFree:");
        if (total > 0 && avail >= 0)
            add("Memory", "%ld MiB / %ld MiB (%ld%%)", (total - avail) / 1024, total / 1024, (total - avail) * 100 / total);
    }

    long layout = syscall(SYS_KEYBOARD_LAYOUT, 0L);
    if (layout >= 0 && layout <= 2) {
        static const char *names[] = {"US", "German", "Dutch"};
        add("Keyboard", "%s layout", names[layout]);
    }

    char mac[64], state[32];
    if (read_all("/sys/class/net/eth0/address", mac, sizeof mac) > 0) {
        trim_nl(mac);
        if (read_all("/sys/class/net/eth0/operstate", state, sizeof state) <= 0) snprintf(state, sizeof state, "unknown");
        trim_nl(state);
        add("Network", "eth0 %s (%s)", state, mac);
    }

    time_t now = time(NULL);
    struct tm *tm = gmtime(&now);
    if (tm) {
        char date[64];
        strftime(date, sizeof date, "%Y-%m-%d %H:%M:%S UTC", tm);
        add("Date", "%s", date);
    }

    if (use_color) {
        char blocks[300];
        int pos = 0;
        for (i = 0; i < 8; i++) pos += snprintf(blocks + pos, sizeof blocks - pos, "\x1b[4%dm   ", i);
        snprintf(blocks + pos, sizeof blocks - pos, "\x1b[0m");
        add(NULL, "%s", "");
        add(NULL, "%s", blocks);
    }

    int nlogo = 0, lw = 0;
    while (logo[nlogo]) {
        int l = (int)strlen(logo[nlogo]);
        if (l > lw) lw = l;
        nlogo++;
    }
    int rows = nlogo > ninfo ? nlogo : ninfo;
    int off = nlogo > ninfo ? (nlogo - ninfo) / 2 : 0;
    for (i = 0; i < rows; i++) {
        if (i < nlogo) printf("%s%-*s%s", CYAN, lw, logo[i], RESET);
        else           printf("%*s", lw, "");
        if (i >= off && i - off < ninfo) printf("   %s", info[i - off]);
        putchar('\n');
    }
    return 0;
}
