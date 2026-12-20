#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

/* Applets compiled into /bin/busybox (see userland/build-busybox.sh). This busybox has no
 * --install, so link each applet name to it; busybox picks the applet from argv[0]. */
static const char *const APPLETS[] = {
    "ls", "cat", "echo", "pwd", "cp", "mv", "rm", "mkdir", "rmdir", "touch", "grep", "sed",
    "head", "tail", "wc", "sleep", "kill", "env", "true", "false", "test", "sort", "uniq",
    "tr", "cut", "basename", "dirname", "chmod", "date", "uname", "tty", "stty", "which",
    "xargs", "find", "ps", "hexdump", "dd", "ln", "sh", "ash", 0
};

static void install_applets(void) {
    char path[64];
    for (int i = 0; APPLETS[i]; i++) {
        snprintf(path, sizeof path, "/bin/%s", APPLETS[i]);
        if (access(path, F_OK) != 0)
            symlink("/bin/busybox", path); /* best effort */
    }
}

int main(void) {
    install_applets();
    setenv("PATH", "/bin:/usr/bin", 1);
    setenv("HOME", "/", 1);
    setenv("TERM", "linux", 1);
    setenv("TERMCAP", "/etc/termcap", 1);
    setenv("PS1", "astro# ", 1);
    if (access("/bin/bash", X_OK) == 0) {
        char *argv[] = {"bash", NULL};
        execv("/bin/bash", argv);
        perror("init-sh: exec /bin/bash");
    }
    char *argv[] = {"sh", NULL};
    execv("/bin/busybox", argv);
    perror("init-sh: exec /bin/busybox");
    return 1;
}