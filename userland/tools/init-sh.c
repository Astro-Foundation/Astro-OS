#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

/* Applets compiled into /bin/busybox (see userland/build-busybox.sh). This busybox has no
 * --install, so link each applet name to it; busybox picks the applet from argv[0]. */
static const char *const APPLETS[] = {
    "ls", "cat", "echo", "pwd", "cp", "mv", "rm", "mkdir", "rmdir", "touch", "grep", "sed",
    "head", "tail", "wc", "sleep", "kill", "env", "true", "false", "test", "sort", "uniq",
    "tr", "cut", "basename", "dirname", "chmod", "date", "uname", "tty", "stty", "which",
    "xargs", "find", "ps", "hexdump", "dd", "ln", "sh", "ash",
    "sync", "clear", "dmesg", "free", "hostname", "less", "more", "nslookup", "ping",
    "printf", "readlink", "seq", "stat", "tee", "top", "uptime", "wget", "whoami", 0
};

/* Persistent home: /home is a symlink to /disk/home, so files and shell history
 * survive reboots. The question is only asked while /disk/home does not exist yet
 * and the user has not already said no. */
#define PERSIST_HOME   "/disk/home"
#define NO_HOME_MARKER "/disk/.astro-no-home"
#define ASK_TIMEOUT_MS 30000

static void install_applets(void) {
    char path[64];
    for (int i = 0; APPLETS[i]; i++) {
        snprintf(path, sizeof path, "/bin/%s", APPLETS[i]);
        if (access(path, F_OK) != 0)
            symlink("/bin/busybox", path); /* best effort */
    }
}

static int is_dir(const char *path) {
    struct stat st;
    return stat(path, &st) == 0 && S_ISDIR(st.st_mode);
}

/* Finds the device mounted at /disk in /proc/mounts. Returns 0 if /disk is not mounted. */
static int disk_device(char *out, size_t size) {
    FILE *f = fopen("/proc/mounts", "r");
    if (!f)
        return 0;
    char line[256], device[64], mountpoint[64];
    int found = 0;
    while (fgets(line, sizeof line, f)) {
        if (sscanf(line, "%63s %63s", device, mountpoint) == 2 && strcmp(mountpoint, "/disk") == 0) {
            snprintf(out, size, "%s", device);
            found = 1;
            break;
        }
    }
    fclose(f);
    return found;
}

/* Returns 1 for yes, 0 for no, -1 if nobody answered (timeout or end of input). */
static int ask_yes_no(const char *question) {
    for (;;) {
        printf("%s (Y/N) ", question);
        fflush(stdout);
        struct pollfd pfd = { .fd = STDIN_FILENO, .events = POLLIN };
        if (poll(&pfd, 1, ASK_TIMEOUT_MS) == 0) {
            printf("\nNo answer, skipping (you will be asked again next boot).\n");
            return -1;
        }
        char buf[32];
        if (!fgets(buf, sizeof buf, stdin))
            return -1;
        char *p = buf;
        while (*p == ' ' || *p == '\t')
            p++;
        if (*p == 'y' || *p == 'Y')
            return 1;
        if (*p == 'n' || *p == 'N')
            return 0;
        printf("Please answer Y or N.\n");
    }
}

/* Returns 1 if /home now points at the persistent directory, 0 otherwise. */
static int setup_persistent_home(void) {
    char device[64];
    if (!disk_device(device, sizeof device))
        return 0; /* no FAT32 volume at /disk */

    if (!is_dir(PERSIST_HOME)) {
        if (access(NO_HOME_MARKER, F_OK) == 0)
            return 0; /* the user already declined */
        char question[160];
        snprintf(question, sizeof question, "Want to set up a persistent home (/home) on %s?", device);
        int answer = ask_yes_no(question);
        if (answer < 0)
            return 0;
        if (answer == 0) {
            int fd = open(NO_HOME_MARKER, O_WRONLY | O_CREAT, 0644);
            if (fd >= 0)
                close(fd);
            printf("OK. Not asking again (delete %s to be asked again).\n", NO_HOME_MARKER);
            return 0;
        }
        if (mkdir(PERSIST_HOME, 0755) != 0 && errno != EEXIST) {
            perror("init-sh: mkdir " PERSIST_HOME);
            return 0;
        }
    }

    /* Replace whatever /home is now (an empty directory or an old link). */
    struct stat st;
    if (lstat("/home", &st) == 0) {
        if (S_ISLNK(st.st_mode))
            unlink("/home");
        else if (S_ISDIR(st.st_mode))
            rmdir("/home");
    }
    if (symlink(PERSIST_HOME, "/home") != 0) {
        perror("init-sh: symlink /home");
        return 0;
    }
    printf("Persistent home ready: /home -> %s\n", PERSIST_HOME);
    return 1;
}

int main(void) {
    install_applets();
    int persistent = setup_persistent_home();
    setenv("PATH", "/bin:/usr/bin", 1);
    setenv("HOME", persistent ? "/home" : "/", 1);
    if (persistent) {
        setenv("HISTFILE", "/home/.bash_history", 1);
        /* The shell never exits cleanly when QEMU is closed, so append history after every command. */
        setenv("PROMPT_COMMAND", "history -a", 1);
        chdir("/home");
    }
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